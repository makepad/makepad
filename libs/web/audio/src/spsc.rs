//! `#![forbid(unsafe_code)]` lock-free / wait-free SPSC primitives for real-time audio.
//!
//! - [`spsc_channel`]: bounded single-producer/single-consumer ring (`SpscProducer<T>` /
//!   `SpscConsumer<T>`) for `GraphCommand`, `GraphEvent`, and `RetiredResource`.
//! - [`AudioSampleRing`]: wait-free atomic `f32` ring (`Box<[AtomicU32]>`) for
//!   `MediaElementAudioSourceNode`, `MediaStreamAudioSourceNode`,
//!   `MediaStreamAudioDestinationNode`, and `AnalyserNode`.

use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

struct SafeSpscInner<T> {
    slots: Box<[Mutex<Option<T>>]>,
    cap: usize,
    mask: usize,
    head: AtomicUsize,
    tail: AtomicUsize,
}

/// Producer half of a bounded, `#![forbid(unsafe_code)]` SPSC ring.
pub struct SpscProducer<T>(Arc<SafeSpscInner<T>>);

/// Consumer half of a bounded, `#![forbid(unsafe_code)]` SPSC ring.
pub struct SpscConsumer<T>(Arc<SafeSpscInner<T>>);

/// Create a bounded SPSC ring channel with capacity rounded up to a power of two (minimum 2).
pub fn spsc_channel<T: Send>(capacity: usize) -> (SpscProducer<T>, SpscConsumer<T>) {
    let cap = capacity.max(2).next_power_of_two();
    let mut slots = Vec::with_capacity(cap);
    for _ in 0..cap {
        slots.push(Mutex::new(None));
    }
    let inner = Arc::new(SafeSpscInner {
        slots: slots.into_boxed_slice(),
        cap,
        mask: cap - 1,
        head: AtomicUsize::new(0),
        tail: AtomicUsize::new(0),
    });
    (SpscProducer(Arc::clone(&inner)), SpscConsumer(inner))
}

impl<T> SpscProducer<T> {
    /// Push a value without blocking or allocating. Returns `Err(val)` when full.
    pub fn push(&self, val: T) -> Result<(), T> {
        let h = self.0.head.load(Ordering::Relaxed);
        let t = self.0.tail.load(Ordering::Acquire);
        if h.wrapping_sub(t) >= self.0.cap {
            return Err(val);
        }
        let idx = h & self.0.mask;
        match self.0.slots[idx].try_lock() {
            Ok(mut slot) => {
                *slot = Some(val);
                drop(slot);
                self.0.head.store(h.wrapping_add(1), Ordering::Release);
                Ok(())
            }
            Err(_) => Err(val),
        }
    }

    pub fn capacity(&self) -> usize {
        self.0.cap
    }

    pub fn len(&self) -> usize {
        let h = self.0.head.load(Ordering::Acquire);
        let t = self.0.tail.load(Ordering::Acquire);
        h.wrapping_sub(t)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<T> SpscConsumer<T> {
    /// Pop the oldest value without blocking or allocating. Returns `None` when empty.
    pub fn pop(&self) -> Option<T> {
        let t = self.0.tail.load(Ordering::Relaxed);
        let h = self.0.head.load(Ordering::Acquire);
        if h == t {
            return None;
        }
        let idx = t & self.0.mask;
        let val = match self.0.slots[idx].try_lock() {
            Ok(mut slot) => slot.take(),
            Err(_) => return None,
        };
        if val.is_some() {
            self.0.tail.store(t.wrapping_add(1), Ordering::Release);
        }
        val
    }

    pub fn capacity(&self) -> usize {
        self.0.cap
    }

    pub fn len(&self) -> usize {
        let h = self.0.head.load(Ordering::Acquire);
        let t = self.0.tail.load(Ordering::Acquire);
        h.wrapping_sub(t)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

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
        let mut data = Vec::with_capacity(total);
        for _ in 0..total {
            data.push(AtomicU32::new(0));
        }
        Self {
            channels,
            capacity_frames,
            mask: capacity_frames - 1,
            sample_rate: AtomicU32::new(sample_rate.max(1)),
            write_pos: AtomicU64::new(0),
            read_pos: AtomicU64::new(0),
            data: data.into_boxed_slice(),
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
        let input_frames = interleaved.len() / 2;
        if input_frames == 0 {
            return 0;
        }
        let w = self.write_pos.load(Ordering::Relaxed);
        let r = self.read_pos.load(Ordering::Acquire);
        let used = w.saturating_sub(r) as usize;
        let free = self.capacity_frames.saturating_sub(used);
        let to_write = input_frames.min(free);
        if to_write == 0 {
            return 0;
        }
        if self.channels == 1 {
            for i in 0..to_write {
                let idx = ((w + i as u64) as usize) & self.mask;
                let mono = 0.5 * (interleaved[2 * i] + interleaved[2 * i + 1]);
                self.data[idx].store(mono.to_bits(), Ordering::Relaxed);
            }
        } else {
            for i in 0..to_write {
                let frame_idx = ((w + i as u64) as usize) & self.mask;
                let base = frame_idx * self.channels;
                self.data[base].store(interleaved[2 * i].to_bits(), Ordering::Relaxed);
                self.data[base + 1].store(interleaved[2 * i + 1].to_bits(), Ordering::Relaxed);
            }
        }
        self.write_pos.store(w + to_write as u64, Ordering::Release);
        to_write
    }

    /// Push planar stereo frames (`left`, `right`) without blocking.
    /// Returns the number of frames accepted.
    pub fn push_planar_stereo(&self, left: &[f32], right: &[f32]) -> usize {
        let input_frames = left.len().min(right.len());
        if input_frames == 0 {
            return 0;
        }
        let w = self.write_pos.load(Ordering::Relaxed);
        let r = self.read_pos.load(Ordering::Acquire);
        let used = w.saturating_sub(r) as usize;
        let free = self.capacity_frames.saturating_sub(used);
        let to_write = input_frames.min(free);
        if to_write == 0 {
            return 0;
        }
        if self.channels == 1 {
            for i in 0..to_write {
                let idx = ((w + i as u64) as usize) & self.mask;
                let mono = 0.5 * (left[i] + right[i]);
                self.data[idx].store(mono.to_bits(), Ordering::Relaxed);
            }
        } else {
            for i in 0..to_write {
                let frame_idx = ((w + i as u64) as usize) & self.mask;
                let base = frame_idx * self.channels;
                self.data[base].store(left[i].to_bits(), Ordering::Relaxed);
                self.data[base + 1].store(right[i].to_bits(), Ordering::Relaxed);
            }
        }
        self.write_pos.store(w + to_write as u64, Ordering::Release);
        to_write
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
        let req = out_l.len().min(out_r.len());
        if req == 0 {
            return 0;
        }
        let r = self.read_pos.load(Ordering::Relaxed);
        let w = self.write_pos.load(Ordering::Acquire);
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
        if to_read > 0 {
            self.read_pos.store(r + to_read as u64, Ordering::Release);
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
