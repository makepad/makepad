//! Mono microphone capture. One callback produces samples and one worker
//! drains them. A HUD can read the meters without consuming any audio.

use super::STT_SAMPLE_RATE;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

#[repr(align(64))]
struct Cursor(AtomicUsize);

/// A fixed SPSC queue. Keep one producer and one consumer for its lifetime.
/// The default capacity holds 1.024 seconds of speech at 16 kHz.
pub struct PcmSpscRing<const N: usize = 16384> {
    slots: Box<[AtomicU32]>,
    write: Cursor,
    read: Cursor,
    dropped: AtomicU64,
    rms_bits: AtomicU32,
    band_bits: [AtomicU32; 16],
}

impl<const N: usize> Default for PcmSpscRing<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> PcmSpscRing<N> {
    pub fn new() -> Self {
        const { assert!(N.is_power_of_two()) };
        Self {
            slots: (0..N).map(|_| AtomicU32::new(0)).collect(),
            write: Cursor(AtomicUsize::new(0)),
            read: Cursor(AtomicUsize::new(0)),
            dropped: AtomicU64::new(0),
            rms_bits: AtomicU32::new(0),
            band_bits: std::array::from_fn(|_| AtomicU32::new(0)),
        }
    }

    /// Producer only. Never wait for room or overwrite unread audio.
    pub fn push(&self, sample: f32) -> bool {
        let write = self.write.0.load(Ordering::Relaxed);
        if write.wrapping_sub(self.read.0.load(Ordering::Acquire)) >= N {
            // Only the producer counts overruns. No retry loop on the audio thread.
            let dropped = self.dropped.load(Ordering::Relaxed);
            self.dropped.store(dropped.wrapping_add(1), Ordering::Relaxed);
            return false;
        }
        self.slots[write & (N - 1)].store(sample.to_bits(), Ordering::Relaxed);
        self.write.0.store(write.wrapping_add(1), Ordering::Release);
        true
    }

    /// Consumer only. Number of samples already published by the callback.
    pub fn available(&self) -> usize {
        let read = self.read.0.load(Ordering::Relaxed);
        self.write.0.load(Ordering::Acquire).wrapping_sub(read).min(N)
    }

    /// Consumer only. Return the number of samples copied in capture order.
    pub fn pop_slice(&self, out: &mut [f32]) -> usize {
        let count = self.available().min(out.len());
        let read = self.read.0.load(Ordering::Relaxed);
        for (i, sample) in out[..count].iter_mut().enumerate() {
            let slot = &self.slots[read.wrapping_add(i) & (N - 1)];
            *sample = f32::from_bits(slot.load(Ordering::Relaxed));
        }
        // The producer can reuse these slots only after the copy completes.
        self.read.0.store(read.wrapping_add(count), Ordering::Release);
        count
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Smoothed RMS of the decimator output, updated every 8 ms.
    pub fn rms(&self) -> f32 {
        f32::from_bits(self.rms_bits.load(Ordering::Relaxed))
    }

    /// Mean-square energies in 500 Hz bands from 0 to 8 kHz.
    pub fn bands(&self) -> [f32; 16] {
        std::array::from_fn(|i| f32::from_bits(self.band_bits[i].load(Ordering::Relaxed)))
    }
}

// A 32-sample Goertzel bank at half-bin centres (250, 750, ... Hz).
// Average four windows per HUD update. No FFT scratch or trig in the callback.
#[derive(Clone, Copy)]
struct Meter {
    coeff: [f32; 16],
    prev: [f32; 16],
    older: [f32; 16],
    energy: [f32; 16],
    sum_sq: f32,
    count: usize,
}

impl Default for Meter {
    fn default() -> Self {
        Self {
            coeff: std::array::from_fn(|i| 2.0 * ((i as f32 + 0.5) * std::f32::consts::TAU / 32.0).cos()),
            prev: [0.0; 16],
            older: [0.0; 16],
            energy: [0.0; 16],
            sum_sq: 0.0,
            count: 0,
        }
    }
}

impl Meter {
    fn update<const N: usize>(&mut self, sample: f32, ring: &PcmSpscRing<N>) {
        self.sum_sq += sample * sample;
        for i in 0..16 {
            let next = sample + self.coeff[i] * self.prev[i] - self.older[i];
            self.older[i] = self.prev[i];
            self.prev[i] = next;
        }
        self.count += 1;
        if self.count % 32 != 0 {
            return;
        }
        for i in 0..16 {
            let (a, b) = (self.prev[i], self.older[i]);
            self.energy[i] += a * a + b * b - self.coeff[i] * a * b;
        }
        self.prev.fill(0.0);
        self.older.fill(0.0);
        if self.count == 128 {
            let rms = (self.sum_sq / 128.0).sqrt();
            let level = 0.75 * ring.rms() + 0.25 * rms;
            ring.rms_bits.store(level.to_bits(), Ordering::Relaxed);
            for (slot, &energy) in ring.band_bits.iter().zip(&self.energy) {
                let power = energy.max(0.0) * (2.0 / (32.0 * 32.0 * 4.0));
                slot.store(power.to_bits(), Ordering::Relaxed);
            }
            self.energy.fill(0.0);
            self.sum_sq = 0.0;
            self.count = 0;
        }
    }
}

/// Owned by the input callback. Fractional sample coverage, filter history
/// and meter windows all carry across device buffer boundaries.
#[derive(Clone, Copy, Default)]
pub struct RtMonoDecimator {
    rate: f64,
    phase: f64,
    sum: f64,
    history: [f32; 2],
    meter: Meter,
}

impl RtMonoDecimator {
    /// Feed the contiguous planes of a device buffer (`AudioBuffer::data`).
    pub fn push_buffer<const N: usize>(&mut self, rate: f64, data: &[f32], channels: usize, ring: &PcmSpscRing<N>) {
        if channels == 0 || data.is_empty() || data.len() % channels != 0 {
            return;
        }
        let frames = data.len() / channels;
        let mono = (0..frames).map(|i| {
            if channels == 1 {
                return data[i];
            }
            (0..channels).map(|c| data[c * frames + i]).sum::<f32>() / channels as f32
        });
        self.push_mono(rate, mono, ring);
    }

    pub fn push_mono<const N: usize>(&mut self, rate: f64, samples: impl Iterator<Item = f32>, ring: &PcmSpscRing<N>) {
        if !rate.is_finite() || rate <= 1.0 {
            return;
        }
        if self.rate != rate {
            self.rate = rate;
            self.phase = 0.0;
            self.sum = 0.0;
            self.history = [0.0; 2];
        }
        // Each input covers 16000 ticks and each output covers rate ticks.
        // Integer device rates keep exact phase even across very short buffers.
        for mut sample in samples {
            if rate == 48_000.0 {
                // This 3-point mean followed by the 3:1 integration below
                // gives the five-tap low-pass [1, 2, 3, 2, 1] / 9.
                let [a, b] = self.history;
                self.history = [b, sample];
                sample = (a + b + sample) / 3.0;
            }
            let mut ticks = STT_SAMPLE_RATE as f64;
            while self.phase + ticks >= rate {
                let used = rate - self.phase;
                let output = ((self.sum + sample as f64 * used) / rate) as f32;
                ring.push(output);
                self.meter.update(output, ring);
                ticks -= used;
                self.phase = 0.0;
                self.sum = 0.0;
            }
            self.phase += ticks;
            self.sum += sample as f64 * ticks;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use std::thread;

    // Per-thread so unrelated tests and their workers cannot affect the proof.
    thread_local! {
        static HEAP_CALLS: Cell<usize> = const { Cell::new(0) };
    }

    struct CountHeap;

    #[global_allocator]
    static ALLOCATOR: CountHeap = CountHeap;

    // SAFETY: the counter uses only static TLS and never allocates. The
    // pointer and layout pass unchanged to the same allocator on both paths.
    unsafe impl GlobalAlloc for CountHeap {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let _ = HEAP_CALLS.try_with(|n| n.set(n.get().wrapping_add(1)));
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            let _ = HEAP_CALLS.try_with(|n| n.set(n.get().wrapping_add(1)));
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[test]
    fn spsc_concurrent_stress_and_overrun_accounting() {
        const N: usize = 32768;
        let ring = PcmSpscRing::<N>::new();
        // Cross both the slot boundary and the machine counter boundary.
        ring.read.0.store(usize::MAX - 127, Ordering::Relaxed);
        ring.write.0.store(usize::MAX - 127, Ordering::Relaxed);
        thread::scope(|scope| {
            let producer = scope.spawn(|| {
                for i in 0..N {
                    assert!(ring.push(i as f32));
                }
            });
            let mut out = [0.0; 97];
            let mut received = 0;
            while received < N {
                let count = ring.pop_slice(&mut out);
                if count == 0 {
                    if producer.is_finished() && ring.available() == 0 {
                        break;
                    }
                    thread::yield_now();
                }
                for &sample in &out[..count] {
                    assert_eq!(sample, received as f32);
                    received += 1;
                }
            }
            producer.join().unwrap();
            assert_eq!(received, N);
        });
        assert_eq!(ring.dropped(), 0);

        let small = PcmSpscRing::<4>::new();
        for i in 0..10 {
            assert_eq!(small.push(i as f32), i < 4);
        }
        assert_eq!(small.dropped(), 6);
        let mut out = [0.0; 4];
        assert_eq!(small.pop_slice(&mut out[..2]), 2);
        assert!(small.push(10.0));
        assert!(small.push(11.0));
        assert_eq!(small.pop_slice(&mut out), 4);
        assert_eq!(out, [2.0, 3.0, 10.0, 11.0]);
        assert_eq!(small.dropped(), 6);
    }

    #[test]
    fn decimator_48k_and_44k1_to_16k_accuracy() {
        let mut decimator = RtMonoDecimator::default();
        for rate in [48_000, 44_100] {
            let ring: PcmSpscRing = PcmSpscRing::new();
            let input: Vec<f32> = (0..rate).map(|i| (std::f32::consts::TAU * 750.0 * i as f32 / rate as f32).sin()).collect();
            // Odd packet size forces filter and fractional phase across boundaries.
            for block in input.chunks(257) {
                decimator.push_buffer(rate as f64, block, 1, &ring);
            }
            assert_eq!(ring.available(), 16_000);
            assert_eq!(ring.dropped(), 0);
            let mut output = vec![0.0; 16_000];
            assert_eq!(ring.pop_slice(&mut output), 16_000);
            let falling = output.windows(2).filter(|pair| pair[0] > 0.0 && pair[1] <= 0.0).count();
            assert_eq!(falling, 750);
            assert!((ring.rms() - 0.5_f32.sqrt()).abs() < 0.02);
            let bands = ring.bands();
            assert!(bands[1] > 0.47 && bands.iter().sum::<f32>() < 0.51);
        }
    }

    #[test]
    fn push_buffer_does_not_allocate_or_free() {
        let before = HEAP_CALLS.with(Cell::get);
        drop(std::hint::black_box(Box::new(1_u32)));
        assert!(HEAP_CALLS.with(Cell::get) > before);
        let mut decimator = RtMonoDecimator::default();
        let ring = PcmSpscRing::<256>::new();
        let mut stereo = [0.25; 1024];
        stereo[512..].fill(0.75);
        let mut out = [0.0; 256];
        let before = HEAP_CALLS.with(Cell::get);
        decimator.push_buffer(48_000.0, &stereo, 2, &ring);
        decimator.push_buffer(44_100.0, &stereo, 2, &ring);
        let count = ring.pop_slice(&mut out);
        assert_eq!(HEAP_CALLS.with(Cell::get), before);
        assert_eq!(count, out.len());
        assert_eq!(ring.dropped(), 170 + 185 - 256);
        assert_eq!(out[100], 0.5);
        assert!(!std::mem::needs_drop::<RtMonoDecimator>());
    }
}
