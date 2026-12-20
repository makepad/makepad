//! Lock-free plumbing of the audio thread.
//!
//! - [`spsc_channel`]: the `makepad-lock-free` ring, whose two ends are owned values, for graph
//!   commands, graph events, retired owners and script blocks. Its capacity is exact.
//! - [`AudioSampleRing`]: wait-free atomic `f32` ring (`Box<[AtomicU32]>`) for
//!   `MediaElementAudioSourceNode`, `MediaStreamAudioSourceNode`,
//!   `MediaStreamAudioDestinationNode`, and `AnalyserNode`.

pub use makepad_lock_free::spsc::{ring as spsc_channel, Consumer as SpscConsumer, Producer as SpscProducer};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Wait-free atomic sample ring (`Box<[AtomicU32]>`) supporting both bounded stereo
/// streaming (media elements / media streams) and overwrite-latest mono taps (`AnalyserNode`).
pub struct AudioSampleRing {
    channels: usize,
    capacity_frames: usize,
    mask: usize,
    sample_rate: AtomicU32,
    write_pos: AtomicU64,
    read_pos: AtomicU64,
    data: Box<[AtomicU32]>,
}

impl AudioSampleRing {
    /// Allocate a sample ring with `capacity_frames` rounded up to a power of two (minimum 256).
    pub fn new(channels: usize, capacity_frames: usize, sample_rate: u32) -> Self {
        let channels = channels.max(1);
        let capacity_frames = capacity_frames.max(256).next_power_of_two();
        let total = capacity_frames * channels;
        let data = (0..total).map(|_| AtomicU32::new(0)).collect();
        Self {
            channels,
            capacity_frames,
            mask: capacity_frames - 1,
            sample_rate: AtomicU32::new(sample_rate.max(1)),
            write_pos: AtomicU64::new(0),
            read_pos: AtomicU64::new(0),
            data,
        }
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn capacity_frames(&self) -> usize {
        self.capacity_frames
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Acquire)
    }

    pub fn set_sample_rate(&self, sr: u32) {
        self.sample_rate.store(sr.max(1), Ordering::Release);
    }

    pub fn write_pos(&self) -> u64 {
        self.write_pos.load(Ordering::Acquire)
    }

    pub fn read_pos(&self) -> u64 {
        self.read_pos.load(Ordering::Acquire)
    }

    /// Number of unread frames currently buffered in the ring.
    pub fn buffered_frames(&self) -> usize {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Acquire);
        w.saturating_sub(r) as usize
    }

    /// Discard any currently buffered frames (consumer-side reset).
    pub fn clear(&self) {
        let w = self.write_pos.load(Ordering::Acquire);
        self.read_pos.store(w, Ordering::Release);
    }

    /// Push interleaved stereo (`[L0, R0, L1, R1, ...]`) frames without blocking.
    /// Returns the number of stereo frames accepted.
    pub fn push_interleaved_stereo(&self, interleaved: &[f32]) -> usize {
        self.push_stereo(interleaved.len() / 2, false, |i| (interleaved[2 * i], interleaved[2 * i + 1]))
    }

    /// Push planar stereo frames (`left`, `right`) without blocking.
    /// Returns the number of frames accepted.
    pub fn push_planar_stereo(&self, left: &[f32], right: &[f32]) -> usize {
        self.push_stereo(left.len().min(right.len()), false, |i| (left[i], right[i]))
    }

    /// Push planar stereo frames of a live stream: readers keep their own cursors
    /// ([`Self::read_planar_at`]), so the writer never waits for one and overwrites the oldest.
    pub fn push_planar_stereo_overwrite(&self, left: &[f32], right: &[f32]) {
        self.push_stereo(left.len().min(right.len()), true, |i| (left[i], right[i]));
    }

    #[inline]
    fn push_stereo(&self, frames: usize, overwrite: bool, sample: impl Fn(usize) -> (f32, f32)) -> usize {
        if !overwrite && frames == 0 { return 0; }
        let w = self.write_pos.load(Ordering::Relaxed);
        let count = if overwrite {
            frames
        } else {
            let r = self.read_pos.load(Ordering::Acquire);
            let free = self.capacity_frames.saturating_sub(w.saturating_sub(r) as usize);
            if free == 0 { return 0; }
            frames.min(free)
        };
        if self.channels == 1 {
            for i in 0..count {
                let idx = ((w + i as u64) as usize) & self.mask;
                let (left, right) = sample(i);
                self.data[idx].store((0.5 * (left + right)).to_bits(), Ordering::Relaxed);
            }
        } else {
            for i in 0..count {
                let base = (((w + i as u64) as usize) & self.mask) * self.channels;
                let (left, right) = sample(i);
                self.data[base].store(left.to_bits(), Ordering::Relaxed);
                self.data[base + 1].store(right.to_bits(), Ordering::Relaxed);
            }
        }
        self.write_pos.store(w + count as u64, Ordering::Release);
        count
    }

    fn live_window(&self, cursor: Option<u64>, backlog: usize) -> (u64, u64) {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = match cursor {
            Some(r) if w.saturating_sub(r) <= (self.capacity_frames / 2) as u64 => r,
            _ => w.saturating_sub(backlog as u64),
        };
        (r, w)
    }

    /// Read a live stream from `cursor`, one of any number of independent readers. A new
    /// reader (`None`), or one the writer has lapped by half the ring, takes up the newest
    /// `backlog` frames. Zero-fills an underrun tail and returns the frames read.
    pub fn read_planar_at(&self, cursor: &mut Option<u64>, backlog: usize, out_l: &mut [f32], out_r: &mut [f32]) -> usize {
        let (r, w) = self.live_window(*cursor, backlog);
        let n = self.read_planar(r, w, out_l, out_r);
        // A reader that has seen nothing yet stays new, so it starts at the stream's first frames.
        if w > 0 { *cursor = Some(r + n as u64); }
        n
    }

    /// The frames [`Self::read_planar_at`] could read now without running short.
    pub fn available_at(&self, cursor: Option<u64>, backlog: usize) -> usize {
        let (r, w) = self.live_window(cursor, backlog);
        w.saturating_sub(r) as usize
    }

    /// Wait-free overwrite push for `AnalyserNode` mono taps. Always advances `write_pos`.
    pub fn push_mono_overwrite(&self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let w = self.write_pos.load(Ordering::Relaxed);
        for (i, &s) in samples.iter().enumerate() {
            let frame_idx = ((w + i as u64) as usize) & self.mask;
            let base = frame_idx * self.channels;
            self.data[base].store(s.to_bits(), Ordering::Relaxed);
        }
        self.write_pos
            .store(w + samples.len() as u64, Ordering::Release);
    }

    /// Pop up to `min(out_l.len(), out_r.len())` frames into planar stereo buffers.
    /// Zero-fills any underrun tail and returns the number of frames actually popped.
    pub fn pop_planar(&self, out_l: &mut [f32], out_r: &mut [f32]) -> usize {
        if out_l.is_empty() || out_r.is_empty() { return 0; }
        let r = self.read_pos.load(Ordering::Relaxed);
        let w = self.write_pos.load(Ordering::Acquire);
        let count = self.read_planar(r, w, out_l, out_r);
        if count > 0 {
            self.read_pos.store(r + count as u64, Ordering::Release);
        }
        count
    }

    #[inline]
    fn read_planar(&self, r: u64, w: u64, out_l: &mut [f32], out_r: &mut [f32]) -> usize {
        let req = out_l.len().min(out_r.len());
        let avail = w.saturating_sub(r) as usize;
        let to_read = req.min(avail);
        if self.channels == 1 {
            for i in 0..to_read {
                let idx = ((r + i as u64) as usize) & self.mask;
                let s = f32::from_bits(self.data[idx].load(Ordering::Relaxed));
                out_l[i] = s;
                out_r[i] = s;
            }
        } else {
            for i in 0..to_read {
                let frame_idx = ((r + i as u64) as usize) & self.mask;
                let base = frame_idx * self.channels;
                out_l[i] = f32::from_bits(self.data[base].load(Ordering::Relaxed));
                out_r[i] = f32::from_bits(self.data[base + 1].load(Ordering::Relaxed));
            }
        }
        if to_read < req {
            out_l[to_read..req].fill(0.0);
            out_r[to_read..req].fill(0.0);
        }
        to_read
    }

    /// Snapshot the most recent `out.len()` mono frames written to the ring (oldest -> newest).
    /// Returns the `write_pos` observed so callers can skip redundant FFT recomputation.
    pub fn snapshot_latest_mono(&self, out: &mut [f32]) -> u64 {
        let w = self.write_pos.load(Ordering::Acquire);
        let n = out.len();
        if n == 0 {
            return w;
        }
        let readable = (w as usize).min(self.capacity_frames).min(n);
        let zero_prefix = n - readable;
        if zero_prefix > 0 {
            out[..zero_prefix].fill(0.0);
        }
        let start_frame = w - readable as u64;
        for i in 0..readable {
            let frame_idx = ((start_frame + i as u64) as usize) & self.mask;
            let base = frame_idx * self.channels;
            out[zero_prefix + i] = f32::from_bits(self.data[base].load(Ordering::Relaxed));
        }
        w
    }
}
