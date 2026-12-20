#![forbid(unsafe_code)]

//! Lock-free, zero-allocation realtime audio mixer for browser `<video>` and `<audio>` elements.
//!
//! Supports up to [`MAX_VOICES`] concurrent media voices. Each voice owns a power-of-two SPSC
//! stereo ring buffer (`RING_FRAMES = 32_768`, ~682 ms at 48 kHz) whose slots carry per-frame
//! `(left, right, pts_ns)`. Generations occupy consecutive runs, with only the newest playable.
//! The realtime audio callback performs zero locks and zero
//! heap allocations, drops stale-generation frames immediately after a seek flush, resamples
//! linearly when `device_rate != 48_000` or `playback_rate != 1.0`, limits the sum of the voices to
//! -1.0..=1.0, and publishes [`AudioClockSnapshot`] for A/V sync.
//!
//! It also mixes up to [`MAX_WEBAUDIO_SLOTS`] live `AudioContext` renderers. A voice tapped by a
//! `MediaElementAudioSourceNode` feeds its 48 kHz frames to the tap instead of the speakers; voices
//! mix before the WebAudio slots in the same callback, so the tap adds no buffer latency.
//! Control changes publish whole destinations. A callback finishes its block with the destination
//! it acquired, then returns any displaced owner for disposal on the control side.

use crate::ai_taps::{AiAudioTapReceiver, AiAudioTeeSink, AiMediaSource, AiTapGate, AudioSource, CaptionSubscriber};
use makepad_lock_free::Slot;
use makepad_platform::audio::{AudioBuffer, AudioInfo};
pub use makepad_web_types::media::MIXER_SAMPLE_RATE;
use makepad_web_types::media::{
    host_instant, host_now_ns, AudioClockSnapshot, AudioOutputHandle, AudioOutputSlot, AudioRenderSource, MediaAudioTap,
    PlaybackClock,
};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Instant;

/// Maximum concurrent `<video>` / `<audio>` voices mixed into the browser audio output. A voice's
/// ring is allocated when it is first claimed.
pub const MAX_VOICES: usize = 64;
/// Fixed SPSC ring capacity per voice in stereo frames (power of two: ~682 ms at 48 kHz).
pub const RING_FRAMES: usize = 32_768;
const RING_MASK: usize = RING_FRAMES - 1;
/// Maximum live `AudioContext` renderers mixed into the browser audio output.
pub const MAX_WEBAUDIO_SLOTS: usize = 16;
const TAP_CHUNK: usize = 256;
/// The value of a generation field that names no generation.
const NO_GENERATION: u64 = u64::MAX;

// A single pending command per destination. Changes before the next block coalesce.
// Three cells suffice: one rendering, one published and one for the next command.
// A handed-back cell is one bit of a word, so even displaced payloads stay in preallocated storage.
const CELLS: usize = 3;
const IN_USE: usize = 4;
// fetch_or(IN_USE) leaves the empty sentinel unchanged if a detach races admission.
const EMPTY: usize = CELLS | IN_USE;

struct Control {
    free: [bool; CELLS],
}

pub(crate) struct RenderSlot<T> {
    cells: [Slot<T>; CELLS],
    published: AtomicUsize,
    /// The cells the callback handed back, one bit each, until control reclaims them.
    retired: AtomicUsize,
    has_retired: Arc<AtomicBool>,
    // Serializes control writers only. Never acquired by render or held during a destructor.
    control: Mutex<Control>,
}

impl<T: Send> RenderSlot<T> {
    pub(crate) fn new(has_retired: &Arc<AtomicBool>) -> Self {
        Self {
            cells: std::array::from_fn(|_| Slot::new(None)),
            published: AtomicUsize::new(EMPTY),
            retired: AtomicUsize::new(0),
            has_retired: has_retired.clone(),
            control: Mutex::new(Control { free: [true; CELLS] }),
        }
    }

    fn active(&self) -> bool {
        self.published.load(Ordering::Acquire) != EMPTY
    }

    fn collect(&self) {
        if self.retired.load(Ordering::Acquire) != 0 {
            self.with_control(|_| ());
        }
    }

    pub(crate) fn replace(&self, value: Option<T>) -> Option<T> {
        self.with_control(|control| {
            let next = if let Some(value) = value {
                // Only the published cell and one in-flight cell can still be outstanding.
                let i = control.free.iter().position(|&free| free).expect("spare render cell");
                control.free[i] = false;
                self.cells[i].replace(Some(value));
                i
            } else {
                EMPTY
            };
            let old = self.published.swap(next, Ordering::AcqRel);
            if old & IN_USE != 0 { return None; }
            control.free[old] = true;
            self.cells[old].replace(None)
        })
    }

    fn with_control<R>(&self, change: impl FnOnce(&mut Control) -> R) -> R {
        let mut retired: [Option<T>; CELLS] = std::array::from_fn(|_| None);
        let mut control = self.control.lock().unwrap_or_else(|p| p.into_inner());
        let returned = self.retired.swap(0, Ordering::AcqRel);
        for (i, value) in retired.iter_mut().enumerate() {
            if returned & 1 << i != 0 {
                *value = self.cells[i].replace(None);
                control.free[i] = true;
            }
        }
        let result = change(&mut control);
        drop(control);
        drop(retired);
        result
    }

    /// The one output callback owns the cell from fetch_or through compare_exchange.
    /// No retry: a concurrent replacement owns the next block and cannot be overwritten.
    #[cfg_attr(relax, relax::no_alloc, relax::no_lock, relax::no_io, relax::bounded_loop)]
    pub(crate) fn render(&self, use_value: impl FnOnce(&mut T) -> bool) -> bool {
        if !self.active() { return false; }
        let i = self.published.fetch_or(IN_USE, Ordering::AcqRel);
        // Control publishes a cell index or the empty sentinel, nothing else.
        if i >= CELLS { return false; }
        let live = self.cells[i].with(use_value).unwrap_or(false);
        let next = if live { i } else { EMPTY };
        let replaced = self.published.compare_exchange(i | IN_USE, next, Ordering::AcqRel, Ordering::Acquire).is_err();
        if replaced || !live {
            // A cell goes back at most once before control reclaims it, so its bit is free.
            self.retired.fetch_or(1 << i, Ordering::Release);
            self.has_retired.store(true, Ordering::Release);
        }
        true
    }
}

/// Monotonic host clock in nanoseconds, on the anchor every media clock shares.
pub fn monotonic_now_ns() -> u64 {
    host_now_ns()
}

#[derive(Default)]
struct VoiceCursor {
    generation: u64,
    frac: f64,
    tap_frac: f64,
}

struct MixScratch {
    voices: VoiceScratch,
    mono: [[f32; TAP_CHUNK]; 2],
}

struct VoiceScratch {
    cursors: [VoiceCursor; MAX_VOICES],
    tap: [[f32; TAP_CHUNK]; 2],
}

/// One voice's lock-free SPSC ring buffer + atomic playback/clock state.
pub struct AudioVoice {
    slot: usize,
    mixer: Weak<BrowserAudioMixer>,
    playing: AtomicBool,
    gain_bits: AtomicU32,
    rate_bits: AtomicU32,
    generation: AtomicU64,
    /// Where the clock stands until the audio thread plays a frame of `generation`. Written by the
    /// voice's owner only, as the three `played` fields are by the audio thread only, so a callback
    /// that overlaps a flush cannot leave an old time under the new generation.
    anchor_pts_ns: AtomicI64,
    anchor_host_ns: AtomicU64,
    played_generation: AtomicU64,
    played_pts_ns: AtomicI64,
    played_host_ns: AtomicU64,
    /// The generation whose last frame is in the ring.
    eos_generation: AtomicU64,
    write_pos: AtomicU64,
    read_pos: AtomicU64,
    /// The producer publishes the start of its newest run before advancing write_pos.
    written_generation: AtomicU64,
    written_from: AtomicU64,
    l: Box<[AtomicU32; RING_FRAMES]>,
    r: Box<[AtomicU32; RING_FRAMES]>,
    pts: Box<[AtomicI64; RING_FRAMES]>,
    tap: RenderSlot<Arc<dyn MediaAudioTap>>,
}

/// One column of a voice's ring, built on the heap: it never passes through the stack.
fn ring_column<T>(zero: impl FnMut() -> T) -> Box<[T; RING_FRAMES]> {
    let column: Vec<T> = std::iter::repeat_with(zero).take(RING_FRAMES).collect();
    column.try_into().unwrap_or_else(|_| unreachable!("a ring column holds RING_FRAMES slots"))
}

impl PlaybackClock for AudioVoice {
    fn snapshot(&self) -> AudioClockSnapshot { self.clock_snapshot() }
}

impl AudioVoice {
    fn new(mixer: &Arc<BrowserAudioMixer>, slot: usize) -> Self {
        Self {
            slot,
            mixer: Arc::downgrade(mixer),
            playing: AtomicBool::new(false),
            gain_bits: AtomicU32::new(1.0_f32.to_bits()),
            rate_bits: AtomicU32::new(1.0_f32.to_bits()),
            generation: AtomicU64::new(0),
            anchor_pts_ns: AtomicI64::new(0),
            anchor_host_ns: AtomicU64::new(0),
            played_generation: AtomicU64::new(NO_GENERATION),
            played_pts_ns: AtomicI64::new(0),
            played_host_ns: AtomicU64::new(0),
            eos_generation: AtomicU64::new(NO_GENERATION),
            write_pos: AtomicU64::new(0),
            read_pos: AtomicU64::new(0),
            written_generation: AtomicU64::new(NO_GENERATION),
            written_from: AtomicU64::new(0),
            l: ring_column(|| AtomicU32::new(0)),
            r: ring_column(|| AtomicU32::new(0)),
            pts: ring_column(|| AtomicI64::new(0)),
            tap: RenderSlot::new(&mixer.has_retired),
        }
    }

    fn collect_retired(&self) {
        if self.tap.has_retired.load(Ordering::Acquire) {
            if let Some(mixer) = self.mixer.upgrade() { mixer.collect_retired(); }
        }
    }

    /// Diverts this voice into `tap` (or back to the speakers with `None`) at a block boundary.
    pub fn set_tap(&self, tap: Option<Arc<dyn MediaAudioTap>>) {
        self.collect_retired();
        self.tap.replace(tap);
    }

    /// Whether a `MediaElementAudioSourceNode` currently diverts this voice.
    pub fn is_tapped(&self) -> bool {
        self.tap.active()
    }

    fn reset_for_claim(&self) {
        // The last producer and callback have both released this slot.
        self.read_pos.store(self.write_pos.load(Ordering::Relaxed), Ordering::Release);
        self.eos_generation.store(NO_GENERATION, Ordering::Release);
        self.set_tap(None);
        self.set_playback_state(false, 1.0, false, 1.0);
        self.flush(self.generation().wrapping_add(1), 0);
    }

    /// Current generation counter of this voice.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Update playback state atomically (non-blocking). A rate that cannot be played (zero,
    /// negative or not a number) holds the voice where it is.
    pub fn set_playback_state(&self, playing: bool, volume: f32, muted: bool, rate: f64) {
        self.collect_retired();
        let gain = if muted || !volume.is_finite() {
            0.0
        } else {
            volume.clamp(0.0, 1.0)
        };
        let playable = rate.is_finite() && rate > 0.0;
        if playable {
            self.rate_bits.store((rate as f32).clamp(0.0625, 16.0).to_bits(), Ordering::Release);
        }
        self.gain_bits.store(gain.to_bits(), Ordering::Release);
        if playing && playable && !self.is_playing() {
            self.anchor_host_ns.store(monotonic_now_ns(), Ordering::Release);
        }
        self.playing.store(playing && playable, Ordering::Release);
        if muted {
            if let Some(mixer) = self.mixer.upgrade() {
                mixer.detach_ai(AudioSource::Voice(self.slot, self.generation()));
            }
        }
    }

    /// Whether the audio callback currently takes frames from this voice.
    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::Acquire)
    }

    /// Half the currently queued audio in wall time. Read only by a worker that
    /// has more PCM to write and found a full ring.
    pub(crate) fn refill_delay(&self) -> std::time::Duration {
        let seconds = f64::from(self.buffered_frames()) / (2.0 * f64::from(MIXER_SAMPLE_RATE) * f64::from(self.rate()));
        std::time::Duration::from_secs_f64(seconds)
    }

    pub(crate) fn rate(&self) -> f32 {
        f32::from_bits(self.rate_bits.load(Ordering::Acquire))
    }

    /// Before the first sample, or during an underrun, the anchor is a position only.
    /// Extrapolating from a paused or stale anchor could skip the entire queued video.
    pub(crate) fn presentation_clock(&self, now_ns: u64) -> AudioClockSnapshot {
        let mut clock = self.clock_snapshot();
        if !clock.drained_eos && (clock.buffered_frames == 0 || self.played_generation.load(Ordering::Acquire) != clock.generation) {
            clock.host_time_ns = now_ns;
        } else {
            clock.host_time_ns = clock.host_time_ns.max(self.anchor_host_ns.load(Ordering::Acquire));
        }
        clock
    }

    /// Bump generation so the realtime audio callback discards all older queued audio without
    /// blocking, and anchor the master clock at `target_pts_ns`.
    pub fn flush(&self, generation: u64, target_pts_ns: i64) {
        self.collect_retired();
        self.anchor_pts_ns.store(target_pts_ns, Ordering::Release);
        self.anchor_host_ns.store(monotonic_now_ns(), Ordering::Release);
        let old = self.generation.swap(generation, Ordering::AcqRel);
        if let Some(mixer) = self.mixer.upgrade() {
            mixer.detach_ai(AudioSource::Voice(self.slot, old));
        }
    }

    /// Mark end-of-stream for `generation`: `drained_eos` turns true once all its frames played.
    /// Frames pushed later withdraw the mark.
    pub fn mark_eos(&self, generation: u64) {
        self.eos_generation.store(generation, Ordering::Release);
    }

    /// Free stereo-frame slots currently available in the ring.
    pub fn free_frames(&self) -> usize {
        let w = self.write_pos.load(Ordering::Relaxed);
        let r = self.read_pos.load(Ordering::Acquire);
        RING_FRAMES.saturating_sub(w.saturating_sub(r) as usize)
    }

    /// Buffered stereo frames currently ahead of the DAC.
    pub fn buffered_frames(&self) -> u32 {
        let r = self.read_pos.load(Ordering::Acquire);
        let w = self.write_pos.load(Ordering::Acquire);
        w.saturating_sub(r) as u32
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
        self.push_stereo_from(generation, start_pts_ns, samples, 0)
    }

    /// Resume a partially accepted packet at its original sample offset.
    #[cfg_attr(relax, relax::no_alloc, relax::no_lock, relax::no_io, relax::bounded_loop)]
    #[cfg_attr(relax, relax::requires(first_frame <= samples.len() / 2))]
    pub(crate) fn push_stereo_from(
        &self,
        generation: u64,
        start_pts_ns: i64,
        samples: &[f32],
        first_frame: usize,
    ) -> usize {
        let Some(rest) = samples.get(first_frame * 2..) else { return 0 };
        let total_frames = rest.len() / 2;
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
        self.eos_generation.store(NO_GENERATION, Ordering::Release);
        for i in 0..to_write {
            let slot = ((w + i as u64) as usize) & RING_MASK;
            let frame = first_frame + i;
            let pts_offset =
                ((frame as i128 * 1_000_000_000) / i128::from(MIXER_SAMPLE_RATE)) as i64;
            self.l[slot].store(rest[i * 2].to_bits(), Ordering::Relaxed);
            self.r[slot].store(rest[i * 2 + 1].to_bits(), Ordering::Relaxed);
            self.pts[slot].store(start_pts_ns.saturating_add(pts_offset), Ordering::Relaxed);
        }
        // A flush can overlap this packet. A single producer finishes the
        // entire old packet before it can start a packet for the new seek.
        if self.written_generation.load(Ordering::Relaxed) != generation {
            self.written_from.store(w, Ordering::Relaxed);
            self.written_generation.store(generation, Ordering::Release);
        }
        self.write_pos.store(w + to_write as u64, Ordering::Release);
        to_write
    }

    /// Latest audio master-clock snapshot.
    pub fn clock_snapshot(&self) -> AudioClockSnapshot {
        loop {
            let generation = self.generation.load(Ordering::Acquire);
            let (pts, host) = if self.played_generation.load(Ordering::Acquire) == generation {
                (&self.played_pts_ns, &self.played_host_ns)
            } else {
                (&self.anchor_pts_ns, &self.anchor_host_ns)
            };
            let (played_pts_ns, host_time_ns) = (pts.load(Ordering::Acquire), host.load(Ordering::Acquire));
            // The producer withdraws the end before it publishes more frames: read in this order,
            // an empty ring with the mark still set has played everything.
            let buffered_frames = self.buffered_frames();
            let ended = self.eos_generation.load(Ordering::Acquire) == generation;
            // Read again what a flush changed meanwhile.
            if self.generation.load(Ordering::Acquire) == generation {
                return AudioClockSnapshot {
                    played_pts_ns,
                    host_time_ns,
                    buffered_frames,
                    generation,
                    drained_eos: ended && buffered_frames == 0,
                };
            }
        }
    }

    /// Pin the destination for the entire block, including all resampling chunks.
    fn mix_into(
        &self, mixer: &BrowserAudioMixer, cursor: &mut VoiceCursor, tap_buf: &mut [[f32; TAP_CHUNK]; 2],
        out_rate: f64, host_time_ns: u64, left: &mut [f32], right: &mut [f32],
    ) {
        let generation = self.generation();
        if cursor.generation != generation {
            *cursor = VoiceCursor { generation, ..Default::default() };
        }
        if !self.tap.render(|tap| {
            let rate = if out_rate.is_finite() && out_rate > 1000.0 { out_rate } else { f64::from(MIXER_SAMPLE_RATE) };
            let frames = left.len().min(right.len()) as f64;
            let exact = frames * f64::from(MIXER_SAMPLE_RATE) / rate + cursor.tap_frac;
            let mut want = exact.floor() as usize;
            cursor.tap_frac = exact - want as f64;
            let [tl, tr] = tap_buf;
            while want > 0 {
                let n = want.min(TAP_CHUNK);
                tl[..n].fill(0.0);
                tr[..n].fill(0.0);
                self.mix_core(mixer, cursor, f64::from(MIXER_SAMPLE_RATE), host_time_ns, &mut tl[..n], &mut tr[..n], Some(&**tap));
                want -= n;
            }
            true
        }) {
            cursor.tap_frac = 0.0;
            self.mix_core(mixer, cursor, out_rate, host_time_ns, left, right, None);
        }
    }

    fn mix_core(
        &self, mixer: &BrowserAudioMixer, cursor: &mut VoiceCursor, out_rate: f64, host_time_ns: u64,
        left: &mut [f32], right: &mut [f32], tap: Option<&dyn MediaAudioTap>,
    ) {
        let cur_gen = cursor.generation;
        let mut r = self.read_pos.load(Ordering::Relaxed);
        let w = self.write_pos.load(Ordering::Acquire);
        let mut frac = cursor.frac;

        // The acquired write position covers the prefix of older generations
        // and at most one playable suffix. A concurrent publication can only
        // move the boundary forward. A callback that started before the seek
        // must never advance through the newer generation's samples.
        let written = self.written_generation.load(Ordering::Acquire);
        let playable_from = if written == cur_gen { self.written_from.load(Ordering::Relaxed).min(w) } else { w };
        if self.generation.load(Ordering::Acquire) != cur_gen {
            if let Some(tap) = tap { tap.push_48k_stereo(left, right); }
            return;
        }
        // Drain stale frames even while paused to make room for preroll.
        if r < playable_from {
            r = playable_from;
            frac = 0.0;
            self.read_pos.store(r, Ordering::Release);
            cursor.frac = frac;
        }

        if !self.playing.load(Ordering::Acquire) {
            if let Some(tap) = tap { tap.push_48k_stereo(left, right); }
            return;
        }

        let gain = f32::from_bits(self.gain_bits.load(Ordering::Acquire));
        let rate = f64::from(self.rate()).clamp(0.0625, 16.0);
        let safe_out_rate = if out_rate.is_finite() && out_rate > 1000.0 {
            out_rate
        } else {
            f64::from(MIXER_SAMPLE_RATE)
        };
        let step = (f64::from(MIXER_SAMPLE_RATE) / safe_out_rate) * rate;
        let frames = left.len().min(right.len());

        let first = r;
        let mut last_pts: Option<i64> = None;

        if (step - 1.0).abs() < 1e-6 {
            // Fast 1:1 48 kHz path: zero interpolation math. Back from another rate it starts on a
            // whole frame.
            frac = 0.0;
            let count = frames.min((w - r) as usize);
            if gain != 0.0 {
                for i in 0..count {
                    let slot = (r + i as u64) as usize & RING_MASK;
                    left[i] += f32::from_bits(self.l[slot].load(Ordering::Relaxed)) * gain;
                    right[i] += f32::from_bits(self.r[slot].load(Ordering::Relaxed)) * gain;
                }
            }
            if count != 0 {
                r += count as u64;
                last_pts = Some(self.pts[(r - 1) as usize & RING_MASK].load(Ordering::Relaxed));
            }
        } else {
            // Linear resampling path (handles 44.1 kHz DACs and playbackRate != 1.0).
            for i in 0..frames {
                if r >= w {
                    break;
                }
                let slot0 = (r as usize) & RING_MASK;
                let l0 = f32::from_bits(self.l[slot0].load(Ordering::Relaxed));
                let r0 = f32::from_bits(self.r[slot0].load(Ordering::Relaxed));
                let t = frac as f32;
                let (sl, sr) = if r + 1 < w {
                    let slot1 = ((r + 1) as usize) & RING_MASK;
                    let l1 = f32::from_bits(self.l[slot1].load(Ordering::Relaxed));
                    let r1 = f32::from_bits(self.r[slot1].load(Ordering::Relaxed));
                    (l0 + (l1 - l0) * t, r0 + (r1 - r0) * t)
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

        // Tee only this voice's consumed 48 kHz source frames. The output
        // buffers may already contain other origins or protected sources.
        if r > first && gain != 0.0 {
            mixer.tee_audio(AudioSource::Voice(self.slot, cur_gen), |tee| {
                for pos in first..r {
                    let i = (pos as usize) & RING_MASK;
                    tee.push_stereo(self.pts[i].load(Ordering::Relaxed),
                        f32::from_bits(self.l[i].load(Ordering::Relaxed)) * gain,
                        f32::from_bits(self.r[i].load(Ordering::Relaxed)) * gain);
                }
            });
        }
        // The producer cannot recycle a single consumed frame until the tap has copied it.
        if let Some(tap) = tap { tap.push_48k_stereo(left, right); }
        self.read_pos.store(r, Ordering::Release);
        cursor.frac = frac;

        if let Some(pts) = last_pts {
            self.played_pts_ns.store(pts, Ordering::Release);
            self.played_host_ns.store(host_time_ns, Ordering::Release);
            self.played_generation.store(cur_gen, Ordering::Release);
        }
    }
}

// The decoder owns the producer until its last handle goes away. An in-flight
// callback independently pins the consumer, so a new claim can reset the whole ring.
const CLAIMED: usize = 1;
const ACTIVE: usize = 2;

#[derive(Default)]
struct VoiceSlot {
    state: AtomicUsize,
    voice: OnceLock<Arc<AudioVoice>>,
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

    /// Only the host owning this concrete voice can bind it to a grant.
    pub fn attach_ai_tee(&self, gate: Arc<AiTapGate>, source: &AiMediaSource) -> Option<AiAudioTapReceiver> {
        if self.voice.generation() != source.source_gen { return None; }
        self.mixer.attach_ai(AudioSource::Voice(self.slot, source.source_gen), gate, source)
    }

    /// Hand off the receiver on the control thread, before the next block.
    pub fn attach_live_captions(&self, gate: Arc<AiTapGate>, source: &AiMediaSource) -> bool {
        let (subscriber, receiver) = {
            let mut slot = self.mixer.caption_subscriber.lock().unwrap_or_else(|e| e.into_inner());
            let Some(subscription) = slot.as_mut() else { return false; };
            let Some(receiver) = self.attach_ai_tee(gate.clone(), source) else { return false; };
            subscription.grants.retain(|grant| grant.is_live_rt());
            subscription.grants.push(gate);
            (subscription.callback.clone(), receiver)
        };
        subscriber(receiver);
        true
    }

    pub fn detach_ai(&self) {
        self.mixer.detach_ai(AudioSource::Voice(self.slot, self.voice.generation()));
    }

    pub fn release(self) {
        drop(self);
    }

    pub(crate) fn retire(&self) {
        let slot = &self.mixer.voices[self.slot];
        if slot.state.fetch_and(!ACTIVE, Ordering::AcqRel) & ACTIVE != 0 {
            self.mixer.active_voices.remove(self.slot);
            self.detach_ai();
            self.voice.playing.store(false, Ordering::Release);
            self.voice.set_tap(None);
        }
    }
}

impl Drop for VoiceHandle {
    fn drop(&mut self) {
        self.retire();
        self.mixer.voices[self.slot].state.fetch_and(!CLAIMED, Ordering::Release);
    }
}

/// The slots a callback has to visit, lowest first. A slot joins once it is ready and leaves before
/// it can be claimed again, so a set bit may be out of date but a live source is never missed.
#[derive(Default)]
struct ActiveSlots(AtomicU64);

const _: () = assert!(MAX_VOICES <= u64::BITS as usize && MAX_WEBAUDIO_SLOTS <= u64::BITS as usize);

impl ActiveSlots {
    fn insert(&self, slot: usize) {
        self.0.fetch_or(1 << slot, Ordering::AcqRel);
    }

    fn remove(&self, slot: usize) {
        self.0.fetch_and(!(1 << slot), Ordering::AcqRel);
    }

    fn iter(&self) -> impl Iterator<Item = usize> {
        let mut left = self.0.load(Ordering::Acquire);
        std::iter::from_fn(move || {
            let slot = (left != 0).then(|| left.trailing_zeros() as usize)?;
            left &= left - 1;
            Some(slot)
        })
    }
}

struct WebAudioSlot {
    claimed: AtomicBool,
    source: RenderSlot<WebAudioSource>,
}

struct WebAudioSource {
    renderer: Box<dyn AudioRenderSource>,
    tee: Option<AudioSource>,
    muted: Arc<AtomicBool>,
}

struct WebAudioSlotHandle {
    tee: Option<AudioSource>,
    mixer: Arc<BrowserAudioMixer>,
    slot: usize,
    muted: Arc<AtomicBool>,
}

impl AudioOutputSlot for WebAudioSlotHandle {
    fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
        if let (true, Some(from)) = (muted, self.tee) { self.mixer.detach_ai(from); }
        self.mixer.collect_retired();
    }

    fn release(&self) -> Option<Box<dyn AudioRenderSource>> {
        let slot = &self.mixer.webaudio[self.slot];
        let old = slot.source.replace(None);
        self.mixer.active_webaudio.remove(self.slot);
        if let Some(from) = self.tee { self.mixer.detach_ai(from); }
        slot.claimed.store(false, Ordering::Release);
        self.mixer.collect_retired();
        old.map(|source| source.renderer)
    }
}

/// Receives what the speakers play, for software echo cancellation of a microphone capture.
/// Called on the realtime audio thread once per rendered block: it must not block or allocate.
pub trait AecRenderTap: Send + Sync {
    /// One block of the final mix as planar stereo at the output device's `sample_rate`.
    fn push_render_stereo(&self, sample_rate: f64, left: &[f32], right: &[f32]);
}

struct CaptionSubscription {
    callback: CaptionSubscriber,
    grants: Vec<Arc<AiTapGate>>,
}

/// Shared multi-voice realtime browser audio mixer.
pub struct BrowserAudioMixer {
    voices: [VoiceSlot; MAX_VOICES],
    webaudio: [WebAudioSlot; MAX_WEBAUDIO_SLOTS],
    active_voices: ActiveSlots,
    active_webaudio: ActiveSlots,
    aec_tap: RenderSlot<Arc<dyn AecRenderTap>>,
    ai_tees: [RenderSlot<AiAudioTeeSink>; 8],
    active_tees: ActiveSlots,
    next_webaudio: AtomicU64,
    // These are control-thread registries, never visited by render.
    ai_routes: Mutex<[Option<(AudioSource, Arc<AiTapGate>)>; 8]>,
    caption_subscriber: Mutex<Option<CaptionSubscription>>,
    has_retired: Arc<AtomicBool>,
    /// Only the output callback enters this slot. Control never replaces or borrows it.
    scratch: Slot<MixScratch>,
    start: Instant,
}

impl Drop for BrowserAudioMixer {
    fn drop(&mut self) {
        // A playback clock can keep a voice alive past mixer shutdown.
        self.collect_retired();
    }
}

impl Default for BrowserAudioMixer {
    fn default() -> Self {
        Self::new()
    }
}

impl BrowserAudioMixer {
    pub fn new() -> Self {
        let has_retired = Arc::new(AtomicBool::new(false));
        Self {
            voices: std::array::from_fn(|_| VoiceSlot::default()),
            webaudio: std::array::from_fn(|_| WebAudioSlot {
                claimed: AtomicBool::new(false),
                source: RenderSlot::new(&has_retired),
            }),
            active_voices: ActiveSlots::default(),
            active_webaudio: ActiveSlots::default(),
            aec_tap: RenderSlot::new(&has_retired),
            ai_tees: std::array::from_fn(|_| RenderSlot::new(&has_retired)),
            active_tees: ActiveSlots::default(),
            next_webaudio: AtomicU64::new(1),
            ai_routes: Mutex::new(std::array::from_fn(|_| None)),
            caption_subscriber: Mutex::new(None),
            has_retired,
            scratch: Slot::new(Some(MixScratch {
                voices: VoiceScratch {
                    cursors: std::array::from_fn(|_| VoiceCursor::default()),
                    tap: [[0.0; TAP_CHUNK]; 2],
                },
                mono: [[0.0; TAP_CHUNK]; 2],
            })),
            start: host_instant(0),
        }
    }

    fn collect_retired(&self) {
        // The usual control call costs one load. Clear before scanning so a concurrent
        // return either joins this drain or requests the next one.
        if !self.has_retired.load(Ordering::Acquire) || !self.has_retired.swap(false, Ordering::AcqRel) { return; }
        self.aec_tap.collect();
        for tee in &self.ai_tees { tee.collect(); }
        for slot in &self.webaudio { slot.source.collect(); }
        for voice in self.voices.iter().filter_map(|s| s.voice.get()) { voice.tap.collect(); }
    }

    pub fn set_caption_subscriber(&self, subscriber: Option<CaptionSubscriber>) {
        let next = subscriber.map(|callback| CaptionSubscription { callback, grants: Vec::new() });
        let old = std::mem::replace(&mut *self.caption_subscriber.lock().unwrap_or_else(|e| e.into_inner()), next);
        // A worker can be transcribing or still opening the model before
        // its first cue. No subscriber means no permission to keep listening.
        if let Some(old) = old {
            for grant in old.grants { grant.revoke(); }
        }
    }

    fn attach_ai(&self, from: AudioSource, gate: Arc<AiTapGate>, source: &AiMediaSource)
        -> Option<AiAudioTapReceiver>
    {
        if !source.permits(gate.stamp()) || !gate.is_live() { return None; }
        let mut routes = self.ai_routes.lock().unwrap_or_else(|e| e.into_inner());
        if let AudioSource::Voice(i, _) = from {
            if self.voices[i].voice.get()?.generation() != source.source_gen { return None; }
        }
        let i = routes.iter().position(|route| route.as_ref().is_none_or(|(_, g)| !g.is_live_rt()))?;
        let (sink, receiver) = AiAudioTeeSink::channel(gate.clone(), from);
        self.ai_tees[i].replace(Some(sink));
        routes[i] = Some((from, gate));
        self.active_tees.insert(i);
        Some(receiver)
    }

    fn detach_ai(&self, from: AudioSource) {
        if self.active_tees.0.load(Ordering::Acquire) == 0 { return; }
        let mut routes = self.ai_routes.lock().unwrap_or_else(|e| e.into_inner());
        let removed: [Option<Arc<AiTapGate>>; 8] = std::array::from_fn(|i| {
            let route = &mut routes[i];
            if route.as_ref()?.0 != from { return None; }
            self.active_tees.remove(i);
            self.ai_tees[i].replace(None);
            route.take().map(|(_, gate)| gate)
        });
        drop(routes);
        for gate in removed.into_iter().flatten() { gate.revoke(); }
    }

    fn tee_audio(&self, from: AudioSource, mut push: impl FnMut(&mut AiAudioTeeSink)) {
        for i in self.active_tees.iter() {
            self.ai_tees[i].render(|tee| {
                if tee.source != from { return true; }
                if !tee.is_live() { return false; }
                push(tee);
                true
            });
        }
    }

    /// Hands every rendered block to `tap` (or stops with `None`) at the next block boundary.
    pub fn set_aec_render_tap(&self, tap: Option<Arc<dyn AecRenderTap>>) {
        self.collect_retired();
        self.aec_tap.replace(tap);
    }

    /// Mixes `source` (one live `AudioContext`) into the output until the handle closes or drops;
    /// `None` when all [`MAX_WEBAUDIO_SLOTS`] are taken.
    pub fn attach_webaudio(self: &Arc<Self>, source: Box<dyn AudioRenderSource>) -> Option<AudioOutputHandle> {
        self.attach_renderer(source, None).map(|(output, _)| output)
    }

    /// Refusing a tap never interrupts the corresponding output.
    pub fn attach_webaudio_tee(self: &Arc<Self>, renderer: Box<dyn AudioRenderSource>,
        gate: Arc<AiTapGate>, source: &AiMediaSource) -> Option<(AudioOutputHandle, Option<AiAudioTapReceiver>)>
    {
        self.attach_renderer(renderer, Some((gate, source)))
    }

    fn attach_renderer(self: &Arc<Self>, source: Box<dyn AudioRenderSource>,
        tap: Option<(Arc<AiTapGate>, &AiMediaSource)>) -> Option<(AudioOutputHandle, Option<AiAudioTapReceiver>)>
    {
        self.collect_retired();
        let slot = self.webaudio.iter().position(|s| {
            s.claimed.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok()
        })?;
        // The previous renderer can finish its callback after the slot is
        // reclaimed. Bind the grant to this renderer, not its reusable index.
        let from = AudioSource::WebAudio(self.next_webaudio.fetch_add(1, Ordering::Relaxed));
        let receiver = tap.and_then(|(gate, source)| self.attach_ai(from, gate, source));
        let tee = receiver.is_some().then_some(from);
        let muted = Arc::new(AtomicBool::new(false));
        self.webaudio[slot].source.replace(Some(WebAudioSource { renderer: source, muted: muted.clone(), tee }));
        self.active_webaudio.insert(slot);
        Some((AudioOutputHandle::new(Box::new(WebAudioSlotHandle { tee, mixer: Arc::clone(self), slot, muted })), receiver))
    }

    /// Live (attached, not yet finished) WebAudio slots.
    pub fn active_webaudio_slots(&self) -> usize {
        self.collect_retired();
        self.webaudio.iter().filter(|s| s.source.active()).count()
    }

    /// Claim a voice slot for a new `<video>`/`<audio>` session (`None` if all are busy).
    pub fn allocate_voice(self: &Arc<Self>) -> Option<VoiceHandle> {
        self.collect_retired();
        for (slot, entry) in self.voices.iter().enumerate() {
            if entry.state.compare_exchange(0, CLAIMED, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                let voice = Arc::clone(entry.voice.get_or_init(|| Arc::new(AudioVoice::new(self, slot))));
                voice.reset_for_claim();
                entry.state.fetch_or(ACTIVE, Ordering::Release);
                self.active_voices.insert(slot);
                return Some(VoiceHandle { mixer: Arc::clone(self), slot, voice });
            }
        }
        None
    }

    /// Render one block of mixed stereo output into planar `left`/`right` buffers.
    /// Zero allocations, zero locks — safe for realtime OS audio threads.
    pub fn render(&self, sample_rate: f64, host_time_ns: u64, left: &mut [f32], right: &mut [f32]) {
        left.fill(0.0);
        right.fill(0.0);
        self.scratch.with(|scratch| {
            self.mix(&mut scratch.voices, sample_rate, host_time_ns, left, right);
        });
    }

    fn mix(&self, scratch: &mut VoiceScratch, sample_rate: f64, host_time_ns: u64, left: &mut [f32], right: &mut [f32]) {
        for i in self.active_voices.iter() {
            let (slot, cursor) = (&self.voices[i], &mut scratch.cursors[i]);
            if slot.state.fetch_or(IN_USE, Ordering::AcqRel) & ACTIVE != 0 {
                // A slot turns active only after its voice is set.
                if let Some(voice) = slot.voice.get() {
                    voice.mix_into(self, cursor, &mut scratch.tap, sample_rate, host_time_ns, left, right);
                }
            }
            slot.state.fetch_and(!IN_USE, Ordering::Release);
        }
        let device_rate = if sample_rate.is_finite() && sample_rate >= 1.0 { sample_rate.round() as u32 } else { MIXER_SAMPLE_RATE };
        for i in self.active_webaudio.iter() {
            self.webaudio[i].source.render(|src| {
                // A muted renderer still drains its commands.
                if src.muted.load(Ordering::Acquire) {
                    src.renderer.render_add(device_rate, host_time_ns, &mut [], &mut [])
                } else if let Some(from) = src.tee {
                    let [tl, tr] = &mut scratch.tap;
                    let mut live = true;
                    for (chunk, (l, r)) in left.chunks_mut(TAP_CHUNK).zip(right.chunks_mut(TAP_CHUNK)).enumerate() {
                        let n = l.len().min(r.len());
                        let time = host_time_ns.saturating_add(chunk as u64 * TAP_CHUNK as u64 * 1_000_000_000 / u64::from(device_rate));
                        tl[..n].fill(0.0);
                        tr[..n].fill(0.0);
                        live = src.renderer.render_add(device_rate, time, &mut tl[..n], &mut tr[..n]);
                        self.tee_audio(from, |tee| tee.push_rendered(device_rate, time, &tl[..n], &tr[..n]));
                        for k in 0..n {
                            l[k] += tl[k];
                            r[k] += tr[k];
                        }
                        if !live { break; }
                    }
                    live
                } else {
                    src.renderer.render_add(device_rate, host_time_ns, left, right)
                }
            });
        }
        for s in left.iter_mut().chain(right.iter_mut()) {
            *s = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 };
        }
        self.aec_tap.render(|tap| {
            tap.push_render_stereo(sample_rate, left, right);
            true
        });
    }

    /// Render directly into a Makepad [`AudioBuffer`] inside `cx.audio_output(0, ...)`.
    pub fn render_audio_buffer(&self, info: AudioInfo, output: &mut AudioBuffer) {
        let host_time_ns = self.start.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
        let channels = output.channel_count();
        let frames = output.frame_count();
        if channels == 0 || frames == 0 { return; }
        if channels >= 2 {
            let (first, rest) = output.data.split_at_mut(frames);
            self.render(info.sample_rate, host_time_ns, first, &mut rest[..frames]);
            rest[frames..].fill(0.0);
        } else {
            let mono = output.channel_mut(0);
            mono.fill(0.0);
            self.scratch.with(|scratch| {
                for chunk in mono.chunks_mut(TAP_CHUNK) {
                    let n = chunk.len();
                    scratch.mono[0][..n].fill(0.0);
                    scratch.mono[1][..n].fill(0.0);
                    let [left, right] = &mut scratch.mono;
                    self.mix(&mut scratch.voices, info.sample_rate, host_time_ns, &mut left[..n], &mut right[..n]);
                    for i in 0..n {
                        chunk[i] = (left[i] + right[i]) * 0.5;
                    }
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_platform::audio::AudioDeviceId;
    use makepad_web_types::ai::TapLeaseStamp;
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn a_seek_preserves_the_new_suffix_across_a_racing_callback_and_ring_wrap() {
        let mixer = Arc::new(BrowserAudioMixer::new());
        let handle = mixer.allocate_voice().unwrap();
        let voice = handle.voice();
        let old = voice.generation();
        voice.set_playback_state(true, 1.0, false, 1.0);
        let stale = vec![0.5; (RING_FRAMES - 4) * 2];
        assert_eq!(voice.push_interleaved_48k_stereo(old, 0, &stale), RING_FRAMES - 4);
        // The callback sampled the generation before the control end sought.
        let mut cursor = VoiceCursor { generation: old, ..Default::default() };
        let new = old + 1;
        voice.flush(new, 1_000_000_000);
        assert_eq!(voice.push_interleaved_48k_stereo(new, 1_000_000_000, &[-0.25; 8]), 4);
        assert_eq!(voice.free_frames(), 0);
        let (mut left, mut right) = ([0.0; 16], [0.0; 16]);
        voice.mix_core(&mixer, &mut cursor, 48_000., 1, &mut left, &mut right, None);
        assert_eq!((left, right), ([0.0; 16], [0.0; 16]));
        voice.set_playback_state(false, 1.0, false, 1.0);
        mixer.render(48_000., 2, &mut left, &mut right);
        assert_eq!(voice.buffered_frames(), 4, "paused seek frees the stale prefix");
        assert_eq!(voice.push_interleaved_48k_stereo(old, 0, &[0.5; 24]), 12);
        assert_eq!(voice.buffered_frames(), 4, "a late packet cannot extend the old prefix");
        assert_eq!(voice.push_interleaved_48k_stereo(new, 1_000_100_000, &[0.375; 24]), 12);
        voice.mark_eos(new);
        voice.set_playback_state(true, 1.0, false, 1.0);
        mixer.render(48_000., 3, &mut left, &mut right);
        assert_eq!(left, right);
        assert_eq!(left[..4], [-0.25; 4]);
        assert_eq!(left[4..], [0.375; 12]);
        let clock = voice.clock_snapshot();
        assert!(clock.drained_eos);
        assert_eq!(clock.played_pts_ns, 1_000_100_000 + 11 * 1_000_000_000 / 48_000);
    }

    #[test]
    fn a_resumed_packet_continues_its_samples_and_timestamps() {
        let mixer = Arc::new(BrowserAudioMixer::new());
        let handle = mixer.allocate_voice().unwrap();
        let voice = handle.voice();
        let generation = voice.generation();
        voice.set_playback_state(true, 1.0, false, 1.0);
        let packet: [f32; 12] = std::array::from_fn(|i| i as f32 / 16.0);
        assert_eq!(voice.push_stereo_from(generation, 1_000, &packet, 6), 0, "nothing past the packet's end");
        assert_eq!(voice.push_stereo_from(generation, 1_000, &packet, 4), 2);
        let (mut left, mut right) = ([0.0; 2], [0.0; 2]);
        mixer.render(48_000., 1, &mut left, &mut right);
        assert_eq!((left, right), ([8.0 / 16.0, 10.0 / 16.0], [9.0 / 16.0, 11.0 / 16.0]));
        assert_eq!(voice.clock_snapshot().played_pts_ns, 1_000 + 5 * 1_000_000_000 / 48_000);
    }

    #[test]
    fn muted_playback_advances_the_clock_and_sends_silence_to_a_tap() {
        struct Silence(AtomicUsize);
        impl MediaAudioTap for Silence {
            fn push_48k_stereo(&self, left: &[f32], right: &[f32]) {
                assert!(left.iter().chain(right).all(|&s| s == 0.0));
                self.0.fetch_add(left.len(), Ordering::Relaxed);
            }
        }
        let mixer = Arc::new(BrowserAudioMixer::new());
        let first = mixer.allocate_voice().unwrap();
        let second = mixer.allocate_voice().unwrap();
        let (audible, muted) = (first.voice(), second.voice());
        audible.set_playback_state(true, 1.0, false, 1.0);
        muted.set_playback_state(true, 1.0, true, 1.0);
        audible.push_interleaved_48k_stereo(audible.generation(), 0, &[0.125; 1800]);
        muted.push_interleaved_48k_stereo(muted.generation(), 0, &[-0.5; 1800]);
        muted.mark_eos(muted.generation());
        let tap = Arc::new(Silence(AtomicUsize::new(0)));
        let (mut left, mut right) = ([0.0; 300], [0.0; 300]);
        for block in 1..=3 {
            if block == 2 { muted.set_tap(Some(tap.clone())); }
            if block == 3 {
                muted.set_tap(None);
                muted.set_playback_state(true, 0.25, false, 1.0);
            }
            mixer.render(48_000., block, &mut left, &mut right);
            assert_eq!(left, right);
            assert_eq!(left, [if block == 3 { 0.0 } else { 0.125 }; 300]);
            let clock = muted.clock_snapshot();
            assert_eq!(clock.host_time_ns, block);
            assert_eq!(clock.played_pts_ns, (block as i64 * 300 - 1) * 1_000_000_000 / 48_000);
            assert_eq!(clock.drained_eos, block == 3);
        }
        assert_eq!(tap.0.load(Ordering::Relaxed), 300);
    }

    #[test]
    fn active_tee_renders_and_retires_while_control_locks_are_held() {
        let mixer = Arc::new(BrowserAudioMixer::new());
        let owner = mixer.allocate_voice().unwrap();
        let voice = owner.voice();
        let generation = voice.generation();
        let source = AiMediaSource {
            context_id: 1, tab_id: 2, frame_id: 3, doc_incarnation: 4, source_gen: generation,
            origin: "https://audio.test".into(), private_sign_in: false, protected_eme: false, cors_tainted: false,
        };
        let gate = AiTapGate::new(TapLeaseStamp {
            capability_id: 1, context_id: 1, tab_id: 2, frame_id: 3, doc_incarnation: 4, source_gen: generation,
            origin: source.origin.clone(), grant_expiry_ms: u64::MAX,
        });
        let mut receiver = owner.attach_ai_tee(gate.clone(), &source).unwrap();
        let owners = Arc::strong_count(&gate);
        voice.push_interleaved_48k_stereo(generation, 0, &[0.25; 1024]);
        voice.set_playback_state(true, 1.0, false, 1.0);
        std::thread::scope(|scope| {
            let routes = mixer.ai_routes.lock().unwrap();
            let subscriber = mixer.caption_subscriber.lock().unwrap();
            let controls = mixer.ai_tees.each_ref().map(|slot| slot.control.lock().unwrap());
            let (done, ready) = mpsc::channel();
            let audio = &mixer;
            let grant = &gate;
            scope.spawn(move || {
                let mut out = AudioBuffer::new_with_size(256, 2);
                for i in 0..2 {
                    let info = AudioInfo { device_id: AudioDeviceId::default(), time: None, sample_rate: 48_000.0 };
                    audio.render_audio_buffer(info, &mut out);
                    assert!(out.data.iter().all(|&x| x == 0.25));
                    assert_eq!(Arc::strong_count(grant), owners);
                    if i == 0 {
                        assert!(receiver.try_recv().is_some());
                        grant.revoke();
                    }
                }
                let _ = done.send(receiver);
            });
            let result = ready.recv_timeout(Duration::from_millis(500));
            drop((controls, subscriber, routes));
            let _receiver = result.expect("render must progress without any tee control lock");
            assert_eq!(Arc::strong_count(&gate), owners, "the callback retains the displaced owner");
            mixer.collect_retired();
            assert_eq!(Arc::strong_count(&gate), owners - 1, "control reclaims the displaced owner");
        });
    }
}
