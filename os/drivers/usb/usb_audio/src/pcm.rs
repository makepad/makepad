//! PCM sample conversion and the per-stream audio ring.
//!
//! Inside the driver every sample is an `i32` at S32 full scale (S16 `<< 16`, S24 `<< 8`), so
//! the whole streaming path is integer arithmetic and builds for the FPU-less kernel. The `f32`
//! converters a host audio API wants (`[-1.0, 1.0]`, `NaN` to 0, `±Inf` to `±1.0`) are in
//! [`float`], compiled only for tests and with the `float-pcm` feature.
//!
//! [`AudioRing`] is a lock-free single-producer single-consumer ring of interleaved frames: the
//! application produces playback and consumes capture, the driver's pump does the other side.
//! Playback reads silence on underrun; capture drops the oldest frames on overrun.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};

/// Sample containers a Type I PCM stream can use, by `bSubslotSize`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleFormat {
    S16Le,
    /// Packed 3-byte little-endian 24-bit.
    S24_3Le,
    /// 4-byte little-endian; 24-bit-in-32 devices carry their bits in the high bytes.
    S32Le,
}

impl SampleFormat {
    pub const fn from_subslot(bytes: u8) -> Option<Self> {
        match bytes {
            2 => Some(SampleFormat::S16Le),
            3 => Some(SampleFormat::S24_3Le),
            4 => Some(SampleFormat::S32Le),
            _ => None,
        }
    }

    pub const fn bytes(self) -> usize {
        match self {
            SampleFormat::S16Le => 2,
            SampleFormat::S24_3Le => 3,
            SampleFormat::S32Le => 4,
        }
    }
}

/// Decodes packed samples into S32-scale `i32`. Returns the samples decoded: the smaller of the
/// whole samples in `src` and `dst.len()`.
pub fn decode_i32(fmt: SampleFormat, src: &[u8], dst: &mut [i32]) -> usize {
    let mut n = 0;
    for (d, s) in dst.iter_mut().zip(src.chunks_exact(fmt.bytes())) {
        *d = match (fmt, s) {
            (SampleFormat::S16Le, [a, b]) => i32::from(i16::from_le_bytes([*a, *b])) << 16,
            (SampleFormat::S24_3Le, [a, b, c]) => i32::from_le_bytes([0, *a, *b, *c]),
            (SampleFormat::S32Le, [a, b, c, e]) => i32::from_le_bytes([*a, *b, *c, *e]),
            _ => 0,
        };
        n += 1;
    }
    n
}

/// Encodes S32-scale `i32` samples, rounding to nearest and saturating. Returns the samples
/// encoded: the smaller of `src.len()` and the whole samples `dst` holds.
pub fn encode_i32(fmt: SampleFormat, src: &[i32], dst: &mut [u8]) -> usize {
    let mut n = 0;
    for (s, d) in src.iter().zip(dst.chunks_exact_mut(fmt.bytes())) {
        let v = i64::from(*s);
        match fmt {
            SampleFormat::S16Le => d.copy_from_slice(&(((v + 0x8000) >> 16).min(i64::from(i16::MAX)) as i16).to_le_bytes()),
            SampleFormat::S24_3Le => {
                let x = (((v + 0x80) >> 8).min(0x7F_FFFF) as i32).to_le_bytes();
                d.copy_from_slice(&x[..3]);
            }
            SampleFormat::S32Le => d.copy_from_slice(&s.to_le_bytes()),
        }
        n += 1;
    }
    n
}

/// `f32` conversions for hosts with an FPU. Not part of the kernel build.
#[cfg(any(test, feature = "float-pcm"))]
pub mod float {
    use super::{decode_i32, encode_i32, SampleFormat};

    /// `NaN` to `0.0`, everything else clamped to `[-1.0, 1.0]` (so `±Inf` to `±1.0`).
    pub fn clamp_unit(x: f32) -> f32 {
        if x.is_nan() {
            0.0
        } else if x > 1.0 {
            1.0
        } else if x < -1.0 {
            -1.0
        } else {
            x
        }
    }

    /// `[-1.0, 1.0]` to S32 scale: `-1.0` is `i32::MIN`, `1.0` saturates to `i32::MAX`.
    pub fn f32_to_i32(x: f32) -> i32 {
        let v = f64::from(clamp_unit(x)) * 2_147_483_648.0;
        if v >= 2_147_483_647.0 {
            i32::MAX
        } else if v >= 0.0 {
            (v + 0.5) as i32
        } else {
            (v - 0.5) as i32
        }
    }

    pub fn i32_to_f32(v: i32) -> f32 {
        (f64::from(v) / 2_147_483_648.0) as f32
    }

    /// Encodes `f32` samples; returns the samples encoded.
    pub fn encode_f32(fmt: SampleFormat, src: &[f32], dst: &mut [u8]) -> usize {
        let mut n = 0;
        for (s, d) in src.iter().zip(dst.chunks_exact_mut(fmt.bytes())) {
            n += encode_i32(fmt, &[f32_to_i32(*s)], d);
        }
        n
    }

    /// Decodes packed samples to `f32` in `[-1.0, 1.0)`; returns the samples decoded.
    pub fn decode_f32(fmt: SampleFormat, src: &[u8], dst: &mut [f32]) -> usize {
        let mut n = 0;
        for (d, s) in dst.iter_mut().zip(src.chunks_exact(fmt.bytes())) {
            let mut v = [0i32];
            decode_i32(fmt, s, &mut v);
            *d = i32_to_f32(v[0]);
            n += 1;
        }
        n
    }
}

/// Frames per stream ring: 4096 stereo S32 frames are 32 KiB.
pub const RING_FRAMES: usize = 4096;

/// Lock-free SPSC ring of interleaved S32-scale frames.
///
/// `head` and `tail` count frames since the start (wrapping); slot `pos & (cap - 1)` holds frame
/// `pos`. The producer writes slots, then publishes `tail` (release); the consumer copies slots
/// below `tail`, then moves `head` with a compare-exchange. `push_overwrite` (capture overrun)
/// moves `head` past the oldest frames before reusing their slots; a consumer whose
/// compare-exchange then fails has read slots that may be reused, discards them and reads again.
pub struct AudioRing {
    channels: usize,
    cap_frames: usize,
    buf: Box<[AtomicI32]>,
    head: AtomicUsize,
    tail: AtomicUsize,
    closed: AtomicBool,
    underrun_frames: AtomicU32,
    dropped_frames: AtomicU32,
}

impl core::fmt::Debug for AudioRing {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AudioRing").field("channels", &self.channels).field("frames", &self.len_frames()).field("closed", &self.is_closed()).finish()
    }
}

impl AudioRing {
    /// A ring of [`RING_FRAMES`] frames of `channels` (at least 1) samples.
    pub fn new(channels: u8) -> Self {
        Self::with_frames(channels, RING_FRAMES)
    }

    /// A ring of `frames` (rounded up to a power of two, at least 2) frames.
    pub fn with_frames(channels: u8, frames: usize) -> Self {
        let channels = usize::from(channels.max(1));
        let cap_frames = frames.max(2).next_power_of_two();
        let buf: Vec<AtomicI32> = (0..cap_frames * channels).map(|_| AtomicI32::new(0)).collect();
        AudioRing {
            channels,
            cap_frames,
            buf: buf.into_boxed_slice(),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            underrun_frames: AtomicU32::new(0),
            dropped_frames: AtomicU32::new(0),
        }
    }

    pub const fn channels(&self) -> usize {
        self.channels
    }

    pub const fn capacity_frames(&self) -> usize {
        self.cap_frames
    }

    pub fn len_frames(&self) -> usize {
        self.tail.load(Ordering::Acquire).wrapping_sub(self.head.load(Ordering::Acquire)).min(self.cap_frames)
    }

    /// The stream stopped or its device went away: no more frames will move.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    /// Silence frames a playback consumer read because the ring was empty.
    pub fn underrun_frames(&self) -> u32 {
        self.underrun_frames.load(Ordering::Relaxed)
    }

    /// Oldest capture frames dropped because the ring was full.
    pub fn dropped_frames(&self) -> u32 {
        self.dropped_frames.load(Ordering::Relaxed)
    }

    fn slot(&self, pos: usize, ch: usize) -> &AtomicI32 {
        &self.buf[(pos & (self.cap_frames - 1)) * self.channels + ch]
    }

    fn write_frames(&self, from: usize, samples: &[i32]) {
        for (i, s) in samples.iter().enumerate() {
            self.slot(from.wrapping_add(i / self.channels), i % self.channels).store(*s, Ordering::Relaxed);
        }
    }

    /// Producer: appends the whole frames of `samples` that fit; returns the frames written.
    pub fn push(&self, samples: &[i32]) -> usize {
        let t = self.tail.load(Ordering::Relaxed);
        let free = self.cap_frames - t.wrapping_sub(self.head.load(Ordering::Acquire)).min(self.cap_frames);
        let n = (samples.len() / self.channels).min(free);
        self.write_frames(t, &samples[..n * self.channels]);
        self.tail.store(t.wrapping_add(n), Ordering::Release);
        n
    }

    /// Producer: appends every whole frame of `samples`, dropping the oldest frames when full.
    /// Returns the frames dropped.
    pub fn push_overwrite(&self, samples: &[i32]) -> usize {
        let frames = samples.len() / self.channels;
        let skip = frames.saturating_sub(self.cap_frames);
        let n = frames - skip;
        let t = self.tail.load(Ordering::Relaxed);
        let mut dropped = skip;
        loop {
            let h = self.head.load(Ordering::Acquire);
            let used = t.wrapping_sub(h).min(self.cap_frames);
            let over = (used + n).saturating_sub(self.cap_frames);
            if over == 0 {
                break;
            }
            if self.head.compare_exchange(h, h.wrapping_add(over), Ordering::AcqRel, Ordering::Acquire).is_ok() {
                dropped += over;
                break;
            }
        }
        self.write_frames(t, &samples[skip * self.channels..frames * self.channels]);
        self.tail.store(t.wrapping_add(n), Ordering::Release);
        if dropped > 0 {
            self.dropped_frames.fetch_add(dropped.min(u32::MAX as usize) as u32, Ordering::Relaxed);
        }
        dropped
    }

    /// Consumer: copies up to `out.len() / channels` frames; returns the frames read.
    pub fn pop(&self, out: &mut [i32]) -> usize {
        let want = out.len() / self.channels;
        loop {
            let h = self.head.load(Ordering::Acquire);
            let t = self.tail.load(Ordering::Acquire);
            let n = t.wrapping_sub(h).min(self.cap_frames).min(want);
            for (i, o) in out[..n * self.channels].iter_mut().enumerate() {
                *o = self.slot(h.wrapping_add(i / self.channels), i % self.channels).load(Ordering::Relaxed);
            }
            if self.head.compare_exchange(h, h.wrapping_add(n), Ordering::AcqRel, Ordering::Acquire).is_ok() {
                return n;
            }
        }
    }

    /// Consumer for playback: fills all of `out`, with silence for the frames the ring did not
    /// have (counted as underrun). Returns the frames that came from the ring.
    pub fn pop_or_silence(&self, out: &mut [i32]) -> usize {
        let n = self.pop(out);
        let filled = n * self.channels;
        out[filled..].fill(0);
        let missing = out.len() / self.channels - n;
        if missing > 0 {
            self.underrun_frames.fetch_add(missing.min(u32::MAX as usize) as u32, Ordering::Relaxed);
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::float::*;
    use super::*;

    #[test]
    fn uac_pcm_f32_s16_s24_3le_s32_roundtrip_and_nan_clamp() {
        // Bytes -> i32 -> bytes and bytes -> f32 -> bytes are lossless in every container.
        let s16: Vec<u8> = [i16::MIN, -1, 0, 1, 12345, i16::MAX].iter().flat_map(|v| v.to_le_bytes()).collect();
        let s24: Vec<u8> = [-0x80_0000i32, -1, 0, 1, 0x12_3456, 0x7F_FFFF].iter().flat_map(|v| v.to_le_bytes()[..3].to_vec()).collect();
        let s32: Vec<u8> = [i32::MIN, -1, 0, 1, 0x1234_5678, i32::MAX].iter().flat_map(|v| v.to_le_bytes()).collect();
        for (fmt, bytes) in [(SampleFormat::S16Le, &s16), (SampleFormat::S24_3Le, &s24), (SampleFormat::S32Le, &s32)] {
            let mut ints = [0i32; 6];
            assert_eq!(decode_i32(fmt, bytes, &mut ints), 6);
            let mut back = vec![0u8; bytes.len()];
            assert_eq!(encode_i32(fmt, &ints, &mut back), 6);
            assert_eq!(&back, bytes, "{fmt:?} integer round trip");
            if fmt != SampleFormat::S32Le {
                let mut fl = [0f32; 6];
                assert_eq!(decode_f32(fmt, bytes, &mut fl), 6);
                let mut back = vec![0u8; bytes.len()];
                assert_eq!(encode_f32(fmt, &fl, &mut back), 6);
                assert_eq!(&back, bytes, "{fmt:?} f32 round trip");
            }
        }
        let mut two = [0i32; 2];
        decode_i32(SampleFormat::S24_3Le, &[0x56, 0x34, 0x12, 0xFF, 0xFF, 0xFF], &mut two);
        assert_eq!(two, [0x12_3456 << 8, -1 << 8], "S24_3LE sign-extends into the high bytes");

        // f32 -> S32 -> f32 is exact for every value S32 can hold exactly.
        for x in [0.0f32, 0.5, -0.5, -1.0, 0.123_456_79, -0.987_654_3, 1.0 / 256.0, -3.0 / 1024.0] {
            let mut b = [0u8; 4];
            encode_f32(SampleFormat::S32Le, &[x], &mut b);
            let mut y = [0f32];
            decode_f32(SampleFormat::S32Le, &b, &mut y);
            assert_eq!(y[0], x, "S32 f32 round trip of {x}");
        }
        assert_eq!((f32_to_i32(-1.0), f32_to_i32(1.0), f32_to_i32(0.5)), (i32::MIN, i32::MAX, 1 << 30));

        // NaN to 0.0, +-Inf and out-of-range to +-1.0, in every container.
        assert_eq!([clamp_unit(f32::NAN), clamp_unit(f32::INFINITY), clamp_unit(f32::NEG_INFINITY), clamp_unit(7.5), clamp_unit(-2.0)], [0.0, 1.0, -1.0, 1.0, -1.0]);
        let mut b = [0u8; 8];
        encode_f32(SampleFormat::S16Le, &[f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1.5], &mut b);
        assert_eq!(b, [0, 0, 0xFF, 0x7F, 0x00, 0x80, 0xFF, 0x7F]);
        let mut b = [0u8; 9];
        encode_f32(SampleFormat::S24_3Le, &[f32::NAN, f32::INFINITY, f32::NEG_INFINITY], &mut b);
        assert_eq!(b, [0, 0, 0, 0xFF, 0xFF, 0x7F, 0x00, 0x00, 0x80]);
        let mut b = [0u8; 12];
        encode_f32(SampleFormat::S32Le, &[f32::NAN, f32::INFINITY, f32::NEG_INFINITY], &mut b);
        assert_eq!(b, [0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0x7F, 0, 0, 0, 0x80]);
        let mut fl = [9f32; 2];
        decode_f32(SampleFormat::S16Le, &[0x00, 0x80, 0xFF, 0x7F], &mut fl);
        assert!(fl[0] == -1.0 && fl[1] < 1.0 && fl[1] > 0.9999, "decoded f32 stays in [-1.0, 1.0)");
        assert_eq!(encode_i32(SampleFormat::S16Le, &[1, 2, 3], &mut [0u8; 5]), 2, "partial destination: whole samples only");

        // The ring: 4096 stereo frames, silence on underrun, oldest dropped on overrun.
        let ring = AudioRing::new(2);
        assert_eq!((ring.capacity_frames(), ring.channels()), (RING_FRAMES, 2));
        let small = AudioRing::with_frames(2, 6);
        assert_eq!(small.capacity_frames(), 8);
        let frames: Vec<i32> = (1..=20).collect();
        assert_eq!(small.push(&frames[..5]), 2, "whole frames only");
        let mut out = [7i32; 8];
        assert_eq!(small.pop_or_silence(&mut out), 2);
        assert_eq!((out, small.underrun_frames()), ([1, 2, 3, 4, 0, 0, 0, 0], 2));
        assert_eq!(small.push_overwrite(&frames), 2, "10 frames into 8 drop the 2 oldest");
        assert_eq!(small.push_overwrite(&[100, 101, 102, 103]), 2);
        let mut all = [0i32; 16];
        assert_eq!(small.pop(&mut all), 8);
        assert_eq!(all, [9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 100, 101, 102, 103]);
        assert_eq!((small.dropped_frames(), small.len_frames(), small.push(&frames[..16])), (4, 0, 8));
        assert_eq!(small.push(&frames[..2]), 0, "playback producer refused when full, never overwrites");
    }
}
