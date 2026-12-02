//! A local stereo clip mixed into the device output.

use crate::spsc::{spsc_ring, SpscConsumer, SpscProducer};
use makepad_teamtalk::resample::Resampler;
use std::cell::UnsafeCell;
use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    Arc,
};

pub const CHUNK_FRAMES: usize = 4096;
pub const CHUNKS: usize = 32;
const _: () = assert!(CHUNKS <= 32);
const SENT: u8 = u8::MAX;
// Source frames per device frame at 384 kHz into 8 kHz.
const MAX_STEP: usize = 48;

struct ClipPool {
    slots: Box<[UnsafeCell<[f32; 2 * CHUNK_FRAMES]>]>,
    dropped: AtomicU32,
}

// SAFETY: only the owner of a slot index accesses its PCM. The ready and spent rings
// publish ownership with release/acquire ordering. An unsent spare hands ownership
// back to the feed through the dropped mask with the same ordering.
unsafe impl Sync for ClipPool {}

#[derive(Clone, Copy)]
struct ChunkMeta {
    slot: u8,
    frames: u32,
    rate: u32,
    start: u64,
    generation: u32,
    last: bool,
}

/// One writable slot of interleaved stereo PCM. Dropping it unsent returns it to its feed.
pub struct Spare {
    pool: Arc<ClipPool>,
    slot: u8,
    pub frames: u32,
    pub rate: u32,
    pub start: u64,
    pub generation: u32,
    pub last: bool,
}

impl Spare {
    pub fn pcm_mut(&mut self) -> &mut [f32] {
        // SAFETY: each index has exactly one owner: a Spare, a ChunkMeta in ready,
        // the callback's current chunk, or a free entry in spent (or the dropped mask).
        // This Spare owns the slot, and its exclusive borrow lasts as long as the slice.
        unsafe { &mut *self.pool.slots[usize::from(self.slot)].get() }
    }
}

impl Drop for Spare {
    fn drop(&mut self) {
        if self.slot != SENT {
            self.pool.dropped.fetch_or(1 << self.slot, Ordering::Release);
        }
    }
}

#[derive(Default)]
struct ClipShared {
    playing: AtomicBool,
    level: AtomicU32,
    generation: AtomicU32,
    position: AtomicU64,
    position_generation: AtomicU32,
    ended: AtomicBool,
    underruns: AtomicU32,
}

/// The device callback's clip voice.
pub struct ClipSpeaker {
    source: ClipCursor,
    shared: Arc<ClipShared>,
    generation: u32,
    left: Resampler,
    right: Resampler,
    gain: f64,
    level: f32,
    last_output: [f32; 2],
    fade_from: [f32; 2],
    fade_remaining: f64,
}

struct ClipCursor {
    pool: Arc<ClipPool>,
    ready: SpscConsumer<ChunkMeta>,
    spent: SpscProducer<u8>,
    current: Option<ChunkMeta>,
    at: usize,
    position: u64,
    rate: u32,
    // Zero inputs still needed to clear the Hermite history after the last source frame.
    tail: Option<u8>,
}

/// The decode worker fills and recycles chunks here.
pub struct ClipFeed {
    pool: Arc<ClipPool>,
    ready: SpscProducer<ChunkMeta>,
    spent: SpscConsumer<u8>,
    reclaimed: u32,
    shared: Arc<ClipShared>,
}

/// Playback controls and progress for the UI.
#[derive(Clone)]
pub struct ClipTransport(Arc<ClipShared>);

/// Allocate the whole pool before installing the callback.
pub fn clip_speaker() -> (ClipSpeaker, ClipFeed, ClipTransport) {
    let pool = Arc::new(ClipPool {
        slots: (0..CHUNKS).map(|_| UnsafeCell::new([0.0; 2 * CHUNK_FRAMES])).collect(),
        dropped: AtomicU32::new(0),
    });
    let (tx, ready) = spsc_ring(CHUNKS);
    let (mut spent, spares) = spsc_ring(CHUNKS);
    let mut reclaimed = 0;
    for slot in 0..CHUNKS as u8 {
        let result = spent.push(slot);
        debug_assert!(result.is_ok(), "the spent ring has room for every slot");
        if let Err(slot) = result { reclaimed |= 1 << slot; }
    }
    let shared = Arc::new(ClipShared { level: AtomicU32::new(1.0f32.to_bits()), ..ClipShared::default() });
    let source = ClipCursor { pool: pool.clone(), ready, spent, current: None, at: 0, position: 0, rate: 48_000, tail: None };
    (ClipSpeaker {
        source, shared: shared.clone(), generation: 0, left: Resampler::new(), right: Resampler::new(),
        gain: 0.0, level: 1.0, last_output: [0.0; 2], fade_from: [0.0; 2], fade_remaining: 0.0,
    },
        ClipFeed { pool, ready: tx, spent: spares, reclaimed, shared: shared.clone() }, ClipTransport(shared))
}

impl ClipFeed {
    /// Take a pool buffer for the next decode.
    pub fn take_spare(&mut self) -> Option<Spare> {
        self.reclaimed |= self.pool.dropped.swap(0, Ordering::Acquire);
        let slot = if self.reclaimed != 0 {
            let slot = self.reclaimed.trailing_zeros() as u8;
            self.reclaimed &= !(1 << slot);
            slot
        } else {
            self.spent.pop()?
        };
        Some(Spare { pool: self.pool.clone(), slot, frames: 0, rate: 0, start: 0, generation: 0, last: false })
    }

    /// Publish a filled slot, returning the spare intact if it cannot be sent.
    pub fn send(&mut self, mut spare: Spare) -> Result<(), Spare> {
        if !Arc::ptr_eq(&self.pool, &spare.pool) || spare.frames == 0 || spare.frames as usize > CHUNK_FRAMES || spare.rate == 0 {
            return Err(spare);
        }
        let result = self.ready.push(ChunkMeta { slot: spare.slot, frames: spare.frames, rate: spare.rate,
            start: spare.start, generation: spare.generation, last: spare.last });
        debug_assert!(result.is_ok(), "a worker-owned slot has a place in ready");
        if result.is_err() { return Err(spare) }
        spare.slot = SENT;
        Ok(())
    }

    pub fn generation(&self) -> u32 { self.shared.generation.load(Ordering::Acquire) }
    pub fn playing(&self) -> bool { self.shared.playing.load(Ordering::Acquire) }
}

impl ClipTransport {
    pub fn set_playing(&self, on: bool) { self.0.playing.store(on, Ordering::Release); }

    /// Set the clip's linear output level. Muting leaves playback running.
    pub fn set_level(&self, level: f32) {
        let level = if level.is_nan() { 0.0 } else { level.clamp(0.0, 1.0) };
        self.0.level.store(level.to_bits(), Ordering::Relaxed);
    }

    /// Invalidate old audio and progress, even when the device is closed.
    pub fn new_generation(&self) -> u32 {
        self.0.generation.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
    }

    pub fn position(&self) -> (u32, u64) {
        let published = self.0.position_generation.load(Ordering::Acquire);
        let frame = self.0.position.load(Ordering::Acquire);
        let current = self.0.generation.load(Ordering::Acquire);
        (current, if current == published { frame } else { 0 })
    }

    pub fn ended(&self) -> bool {
        let published = self.0.position_generation.load(Ordering::Acquire);
        self.0.ended.load(Ordering::Acquire) && published == self.0.generation.load(Ordering::Acquire)
    }

    pub fn underruns(&self) -> u32 { self.0.underruns.load(Ordering::Relaxed) }
}

impl ClipCursor {
    fn prepare(&mut self, generation: u32, shared: &ClipShared) -> bool {
        loop {
            if let Some(chunk) = &self.current {
                if chunk.generation == generation && self.at < chunk.frames as usize {
                    self.rate = chunk.rate;
                    return true;
                }
                // A seek during this block can put *next* generation's data in the queue.
                if chunk.generation != generation && shared.generation.load(Ordering::Acquire) != generation {
                    return false;
                }
                let result = self.spent.push(chunk.slot);
                debug_assert!(result.is_ok(), "a callback-owned slot has a place in spent");
                if result.is_err() { return false }
                self.current = None;
            }
            if self.tail.is_some() { return false }
            self.current = self.ready.pop();
            if self.current.is_none() { return false }
            self.at = 0;
        }
    }

    fn next(&mut self, ready: &mut bool, generation: u32, shared: &ClipShared, underrun: &mut bool) -> [f32; 2] {
        if !*ready {
            if let Some(tail) = &mut self.tail {
                *tail = tail.saturating_sub(1);
            } else {
                *underrun = true;
            }
            return [0.0; 2];
        }
        let chunk = self.current.as_ref().unwrap();
        let index = self.at * 2;
        // SAFETY: popping this metadata acquired the slot. Both samples are copied
        // before prepare can publish its index to the worker again.
        let pcm = unsafe { &*self.pool.slots[usize::from(chunk.slot)].get() };
        let pair = [pcm[index], pcm[index + 1]];
        self.at += 1;
        self.position = chunk.start.saturating_add(self.at as u64);
        if self.at == chunk.frames as usize {
            if chunk.last { self.tail = Some(4); }
            *ready = self.prepare(generation, shared);
        }
        pair
    }
}

impl ClipSpeaker {
    /// Add the clip to the first two device channels, or downmix it to mono.
    pub fn add_planar(&mut self, rate: f64, frames: usize, channels: usize, data: &mut [f32]) {
        if frames == 0 || channels == 0 || frames > data.len() / channels || !rate.is_finite() || rate <= 0.0 {
            return;
        }
        let generation = self.shared.generation.load(Ordering::Acquire);
        let playing = self.shared.playing.load(Ordering::Acquire);
        let generation_changed = generation != self.generation;
        if generation_changed {
            self.generation = generation;
            self.left.reset();
            self.right.reset();
            self.fade_from = self.last_output;
            self.fade_remaining = if self.last_output == [0.0; 2] { 0.0 } else { 1.0 };
            self.gain = 0.0;
            self.source.tail = None;
            self.source.position = 0;
            self.shared.ended.store(false, Ordering::Release);
            self.shared.position.store(0, Ordering::Release);
            self.shared.position_generation.store(generation, Ordering::Release);
        }
        let target_level = f32::from_bits(self.shared.level.load(Ordering::Relaxed));
        if self.gain == 0.0 && self.fade_remaining == 0.0 {
            self.level = target_level;
        }
        if !generation_changed && self.fade_remaining == 0.0 && ((!playing && self.gain == 0.0) || self.source.tail == Some(0)) {
            return;
        }
        let mut voice_level = f64::from(self.level);
        let level_step = (f64::from(target_level) - voice_level) / frames as f64;
        let mut ready = self.source.prepare(generation, &self.shared);
        let mut underrun = false;
        let fade_frames = (rate * 0.005).ceil().max(1.0);
        let mut gain = (self.gain * fade_frames).round();
        let mut remaining = (self.fade_remaining * fade_frames).round();
        let mut source_rate = 0;
        // After a rate switch, a phase just below one plus MAX_STEP can round up to MAX_STEP + 1.
        let mut pending_right = [0.0; MAX_STEP + 1];
        for i in 0..frames {
            let pull = gain > 0.0 || (playing && (ready || self.source.position != 0));
            if !pull {
                underrun |= playing;
                if remaining == 0.0 { break }
            }
            if self.source.tail == Some(0) && remaining == 0.0 { break }
            if self.source.rate != source_rate {
                source_rate = self.source.rate;
                let step = (f64::from(source_rate) / rate).clamp(1.0 / MAX_STEP as f64, MAX_STEP as f64);
                self.left.set_ratio(step, 1.0, 0.0);
                self.right.set_ratio(step, 1.0, 0.0);
            }
            let (left, right) = if pull {
                let mut count = 0;
                let left = self.left.pull(|| {
                    let [l, r] = self.source.next(&mut ready, generation, &self.shared, &mut underrun);
                    pending_right[count] = r;
                    count += 1;
                    l
                });
                // Same ratio and phase as `left`, so the right pull asks for exactly `count` inputs.
                let mut right_samples = pending_right[..count].iter();
                (left, self.right.pull(|| right_samples.next().copied().unwrap_or(0.0)))
            } else { (0.0, 0.0) };
            gain = if playing && pull { (gain + 1.0).min(fade_frames) } else { (gain - 1.0).max(0.0) };
            remaining = (remaining - 1.0).max(0.0);
            if level_step != 0.0 {
                voice_level = if i + 1 == frames { f64::from(target_level) } else { voice_level + level_step };
            }
            let level = (gain / fade_frames) as f32 * voice_level as f32;
            let old = (remaining / fade_frames) as f32;
            let l = left * level + self.fade_from[0] * old;
            let r = right * level + self.fade_from[1] * old;
            self.last_output = [l, r];
            let first = if channels == 1 { (l + r) * 0.5 } else {
                data[frames + i] = (data[frames + i] + r).clamp(-1.0, 1.0);
                l
            };
            data[i] = (data[i] + first).clamp(-1.0, 1.0);
        }
        self.level = target_level;
        self.gain = gain / fade_frames;
        self.fade_remaining = remaining / fade_frames;
        self.shared.position.store(self.source.position, Ordering::Release);
        if self.source.tail == Some(0) && remaining == 0.0 { self.shared.ended.store(true, Ordering::Release); }
        if underrun { self.shared.underruns.fetch_add(1, Ordering::Relaxed); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue(feed: &mut ClipFeed, start: u64, frames: usize, last: bool, sample: impl Fn(u64) -> [f32; 2]) {
        let mut chunk = feed.take_spare().expect("a spare from the pool");
        let pcm = chunk.pcm_mut();
        for (i, lr) in pcm[..2 * frames].chunks_exact_mut(2).enumerate() {
            lr.copy_from_slice(&sample(start + i as u64));
        }
        chunk.frames = frames as u32;
        chunk.rate = 48_000;
        chunk.start = start;
        chunk.generation = feed.generation();
        chunk.last = last;
        assert!(feed.send(chunk).is_ok());
    }

    fn ramp(frame: u64) -> [f32; 2] {
        let x = (frame + 1) as f32 / 4096.0;
        [x, -x]
    }

    #[test]
    fn clip_speaker_plays_chunks_in_order_and_reports_position() {
        let (mut speaker, mut feed, transport) = clip_speaker();
        for i in 0..3 {
            queue(&mut feed, i * 405, 405, i == 2, ramp);
        }
        transport.set_playing(true);
        for block in 0..3 {
            let mut out = [0.0; 1024];
            speaker.add_planar(48_000.0, 512, 2, &mut out);
            for i in 0..512 {
                let frame = block * 512 + i;
                let gain = ((frame + 1) as f32 / 240.0).min(1.0);
                let x = if (2..1217).contains(&frame) { ramp((frame - 2) as u64)[0] * gain } else { 0.0 };
                assert!((out[i] - x).abs() < 1e-5 && (out[512 + i] + x).abs() < 1e-5,
                    "stereo source ramp at device frame {frame}");
            }
            assert_eq!(transport.position(), (feed.generation(), ((block + 1) * 512).min(1215) as u64));
            assert_eq!(transport.ended(), block == 2);
        }
        assert_eq!(transport.underruns(), 0, "EOF is an ordinary end of stream");
        let unsent = feed.take_spare().unwrap();
        let slot = unsent.slot;
        drop(unsent);
        let spares: Vec<_> = std::iter::from_fn(|| feed.take_spare()).collect();
        assert_eq!(spares.len(), CHUNKS, "played and dropped slots all return");
        assert_eq!(spares[0].slot, slot, "an unsent spare returns before the spent slots");
        let mut slots: Vec<_> = spares.iter().map(|spare| spare.slot).collect();
        slots.sort_unstable();
        assert!(slots.into_iter().eq(0..CHUNKS as u8), "each slot returns exactly once");
    }

    #[test]
    fn a_new_generation_silences_what_was_queued() {
        let (mut speaker, mut feed, transport) = clip_speaker();
        for i in 0..8 {
            queue(&mut feed, i * 300, 300, i == 7, |_| [0.5; 2]);
        }
        transport.set_playing(true);
        let mut block = [0.0; 512];
        speaker.add_planar(48_000.0, 512, 1, &mut block);
        assert_eq!(block[511], 0.5);
        let generation = transport.new_generation();
        block.fill(0.0);
        speaker.add_planar(48_000.0, 512, 1, &mut block);
        assert!((block[0] - 0.5).abs() < 0.003, "seek starts fading at the previous output level");
        assert!(block[240..].iter().all(|&x| x == 0.0));
        assert!(!transport.ended(), "the stale last chunk cannot end the new clip");
        let mut spares: Vec<_> = std::iter::from_fn(|| feed.take_spare()).collect();
        assert_eq!(spares.len(), CHUNKS, "even queued stale chunks return to the worker");
        let mut new = spares.pop().unwrap();
        new.pcm_mut().fill(-0.25);
        new.generation = generation;
        new.rate = 48_000;
        new.frames = 300;
        new.start = 9000;
        new.last = true;
        let slot = new.slot;
        let (_speaker, mut other, _transport) = clip_speaker();
        let mut new = other.send(new).expect_err("another feed must refuse this spare");
        assert_eq!((new.slot, new.frames, new.rate, new.start, new.generation, new.last),
            (slot, 300, 48_000, 9000, generation, true), "a refused spare keeps its metadata");
        assert!(new.pcm_mut().iter().all(|&x| x == -0.25), "a refused spare keeps its PCM");
        assert!(feed.send(new).is_ok());
        block.fill(0.0);
        speaker.add_planar(48_000.0, 512, 1, &mut block);
        assert_eq!(block[280], -0.25);
        assert_eq!(transport.position(), (generation, 9300));
        assert!(transport.ended());
        transport.new_generation();
        assert!(!transport.ended(), "a seek immediately clears EOF");
    }

    #[test]
    fn pause_holds_the_chunk_and_resume_continues() {
        let (mut speaker, mut feed, transport) = clip_speaker();
        queue(&mut feed, 0, 1800, false, ramp);
        transport.set_playing(true);
        let mut block = [0.0; 512];
        speaker.add_planar(48_000.0, 256, 1, &mut block[..256]);
        transport.set_playing(false);
        block.fill(0.0);
        speaker.add_planar(48_000.0, 256, 2, &mut block);
        for i in 0..256 {
            let gain = (1.0 - (i + 1) as f32 / 240.0).max(0.0);
            assert!((block[i] - gain * ramp((254 + i) as u64)[0]).abs() < 1e-5, "pause frame {i}");
        }
        let held = transport.position();
        assert_eq!(held, (feed.generation(), 496), "the fade consumes 5 ms of source");
        block.fill(0.0);
        speaker.add_planar(48_000.0, 256, 2, &mut block);
        assert_eq!(transport.position(), held);
        assert!(block.iter().all(|&x| x == 0.0));
        transport.set_playing(true);
        speaker.add_planar(48_000.0, 256, 2, &mut block);
        for i in 0..256 {
            let gain = ((i + 1) as f32 / 240.0).min(1.0);
            assert!((block[i] - gain * ramp(held.1 - 2 + i as u64)[0]).abs() < 1e-5, "resume frame {i}");
        }
        transport.set_playing(false);
        let generation = transport.new_generation();
        queue(&mut feed, 9000, 512, true, |_| [0.5; 2]);
        block.fill(0.0);
        speaker.add_planar(48_000.0, 256, 2, &mut block);
        assert_eq!(transport.position(), (generation, 0), "fading the old output leaves the new clip parked");
        assert!(!transport.ended());
        transport.set_playing(true);
        speaker.add_planar(48_000.0, 256, 2, &mut block);
        assert_eq!(transport.position(), (generation, 9256));
    }

    #[test]
    fn a_level_scales_ramps_and_keeps_the_position() {
        const FRAMES: usize = 256;
        let (mut speaker, mut feed, transport) = clip_speaker();
        queue(&mut feed, 0, 8 * FRAMES, false, |_| [1.0, -0.5]);
        let mut render = || {
            let mut out = [0.0; 2 * FRAMES];
            speaker.add_planar(48_000.0, FRAMES, 2, &mut out);
            out
        };

        transport.set_playing(true);
        render(); // Fill the resampler history and finish the 5 ms playback fade.
        let before_full = transport.position().1;
        let full = render();
        let full_advance = transport.position().1 - before_full;
        assert_eq!(full_advance, FRAMES as u64, "full level consumes one source frame per device frame");
        assert!(full[..FRAMES].iter().all(|&x| x == 1.0) && full[FRAMES..].iter().all(|&x| x == -0.5),
            "the default level preserves both channels");

        transport.set_level(0.5);
        let ramp = render();
        for i in 0..FRAMES {
            let expected = 1.0 - (i + 1) as f32 * (0.5 / FRAMES as f32);
            assert_eq!((ramp[i], ramp[FRAMES + i]), (expected, -0.5 * expected),
                "both channels take one equal step toward half level at frame {i}");
        }
        let half = render();
        assert!(half.iter().zip(full).all(|(&h, f)| h == 0.5 * f), "the next whole block stays at half level");

        transport.set_level(0.0);
        render(); // Ramp down before measuring a whole block at mute.
        let before_mute = transport.position().1;
        let muted = render();
        assert!(muted.iter().all(|&x| x == 0.0), "mute silences both channels");
        assert_eq!(transport.position().1 - before_mute, full_advance, "mute advances the clock as at full level");

        transport.set_playing(false);
        render();
        transport.set_level(0.25);
        transport.set_playing(true);
        let resumed = render();
        assert_eq!(resumed[0], 0.25 / 240.0, "the first frame of the playback fade uses the level set while silent");

        transport.new_generation();
        transport.set_level(0.0);
        let seek = render();
        assert_eq!(seek[0], 0.25 * (239.0 / 240.0), "the old generation fades from its saved output level");
    }

    #[test]
    fn device_rate_and_layout_changes_are_safe() {
        let (mut speaker, mut feed, transport) = clip_speaker();
        let tone = |frame| 0.5 * (frame as f64 * std::f64::consts::TAU / 48.0).sin() as f32;
        queue(&mut feed, 0, CHUNK_FRAMES, false, |f| [tone(f), 0.0]);
        transport.set_playing(true);
        let mut tiny = [0.7; 2];
        for (rate, frames, channels) in [(48_000.0, 0, 1), (48_000.0, 2, 0),
            (48_000.0, usize::MAX, 2), (f64::NAN, 2, 1), (0.0, 2, 1)] {
            speaker.add_planar(rate, frames, channels, &mut tiny);
        }
        assert_eq!(tiny, [0.7; 2]);
        assert_eq!(transport.position().1, 0);
        let mut mono = [0.0; 2205];
        speaker.add_planar(44_100.0, 2205, 1, &mut mono);
        for (i, &sample) in mono.iter().enumerate().skip(221) {
            let phase = (i as f64 * 48_000.0 / 44_100.0 - 2.0) * std::f64::consts::TAU / 48.0;
            assert!((sample - 0.25 * phase.sin() as f32).abs() < 1e-4, "mono downmix at {i}");
        }
        let crossings: Vec<_> = mono.windows(2).enumerate().skip(221)
            .filter(|(_, pair)| pair[0] <= 0.0 && pair[1] > 0.0).map(|(i, _)| i).collect();
        let hz = 44_100.0 * (crossings.len() - 1) as f64 / (crossings.last().unwrap() - crossings[0]) as f64;
        assert!((hz - 1000.0).abs() < 5.0, "{hz} Hz at the new device rate");
        let mut surround = [0.8; 6 * 96];
        speaker.add_planar(96_000.0, 96, 6, &mut surround);
        assert!(surround[..96].contains(&1.0), "the clip adds to and clamps the existing left channel");
        assert!(surround[96..].iter().all(|&x| x == 0.8), "silent right and other channels retain their mix");
        assert!(transport.position().1.abs_diff(2448) <= 2, "the switch consumes 48 more source frames");

        let generation = transport.new_generation();
        let mut fast = feed.take_spare().unwrap();
        fast.start = 0;
        fast.rate = 384_000;
        fast.frames = 128;
        fast.generation = generation;
        fast.last = false;
        assert!(feed.send(fast).is_ok());
        let almost_unity = f64::from_bits(384_000.0f64.to_bits() + 1);
        speaker.add_planar(almost_unity, 1, 2, &mut [0.0; 2]);
        speaker.add_planar(8000.0, 2, 2, &mut [0.0; 4]);
        assert_eq!(transport.position(), (generation, 50), "the rounded phase takes 49 inputs on one pull");
    }
}
