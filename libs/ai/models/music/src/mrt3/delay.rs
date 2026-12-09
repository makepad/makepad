//! Tunable output offset: a fixed-size stereo circular delay (up to 320 ms = 15,360 pairs at
//! 48 kHz) whose delay follows the live `offset_ms` with a 5 ms (240-sample) linear crossfade
//! between the old and new read positions, so offset changes never click.

use super::{MRT3_FRAME_SAMPLES, MRT3_SAMPLE_RATE};

/// 5 ms at 48 kHz.
pub const CROSSFADE_SAMPLES: usize = 240;

pub struct CausalDelayLine {
    ring: Vec<f32>, // interleaved stereo, capacity pairs
    capacity: usize,
    max_delay: usize,
    write: usize,
    active_delay: Option<usize>,
}

impl CausalDelayLine {
    pub fn new(max_delay_ms: f32) -> Self {
        let max_delay = (max_delay_ms.max(0.0) * (MRT3_SAMPLE_RATE as f32 / 1000.0)).round() as usize;
        let capacity = max_delay + 1;
        Self { ring: vec![0.0; capacity * 2], capacity, max_delay, write: 0, active_delay: None }
    }

    pub fn reset(&mut self) {
        self.ring.fill(0.0);
        self.write = 0;
        self.active_delay = None;
    }

    /// Delay in samples for `offset_ms` (`round(offset_ms * 48)`, clamped to the ring).
    pub fn delay_samples(&self, offset_ms: f32) -> usize {
        let ms = if offset_ms.is_finite() { offset_ms.max(0.0) } else { 0.0 };
        ((ms * (MRT3_SAMPLE_RATE as f32 / 1000.0)).round() as usize).min(self.max_delay)
    }

    fn read(&self, delay: usize) -> (f32, f32) {
        let p = (self.write + self.capacity - delay) % self.capacity;
        (self.ring[2 * p], self.ring[2 * p + 1])
    }

    /// Delays one 1920-sample stereo frame. The first frame after `new`/`reset` takes the target
    /// directly; a later change fades from the old delay to the new one over 240 samples, which
    /// always completes inside the frame.
    pub fn process_frame(&mut self, input_stereo_1920: &[f32], target_offset_ms: f32, out_stereo_1920: &mut [f32]) {
        assert_eq!(input_stereo_1920.len(), MRT3_FRAME_SAMPLES * 2, "delay input frame");
        assert_eq!(out_stereo_1920.len(), MRT3_FRAME_SAMPLES * 2, "delay output frame");
        let target = self.delay_samples(target_offset_ms);
        let from = *self.active_delay.get_or_insert(target);
        self.active_delay = Some(target);
        for n in 0..MRT3_FRAME_SAMPLES {
            self.ring[2 * self.write] = input_stereo_1920[2 * n];
            self.ring[2 * self.write + 1] = input_stereo_1920[2 * n + 1];
            let (l, r) = if from != target && n < CROSSFADE_SAMPLES {
                let a = (n + 1) as f32 / CROSSFADE_SAMPLES as f32;
                let (l0, r0) = self.read(from);
                let (l1, r1) = self.read(target);
                ((1.0 - a) * l0 + a * l1, (1.0 - a) * r0 + a * r1)
            } else {
                self.read(target)
            };
            out_stereo_1920[2 * n] = l;
            out_stereo_1920[2 * n + 1] = r;
            self.write = (self.write + 1) % self.capacity;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn causal_delay_line_exact_sample_offset_and_clickless_crossfade() {
        let mut line = CausalDelayLine::new(320.0);
        assert_eq!((line.capacity, line.delay_samples(320.0), line.delay_samples(900.0)), (15_361, 15_360, 15_360), "320 ms ring");
        for offset_ms in [0.0f32, 10.0, 1.234, 40.0, 319.99] {
            line.reset();
            let expect = (offset_ms * 48.0).round() as usize;
            let mut found = None;
            let mut out = vec![0.0f32; 3840];
            for frame in 0..10 {
                let mut input = vec![0.0f32; 3840];
                if frame == 0 {
                    input[0] = 1.0; // left impulse at sample 0
                    input[1] = -0.5; // right impulse at sample 0
                }
                line.process_frame(&input, offset_ms, &mut out);
                for n in 0..1920 {
                    if out[2 * n] != 0.0 {
                        assert!(found.is_none(), "single impulse for {offset_ms} ms");
                        assert_eq!((out[2 * n], out[2 * n + 1]), (1.0, -0.5), "impulse passes unchanged");
                        found = Some(frame * 1920 + n);
                    }
                }
            }
            assert_eq!(found, Some(expect), "impulse delayed by round({offset_ms} * 48) samples");
        }
        // A 100 Hz tone through live offset changes: bounded per-sample step everywhere.
        line.reset();
        let mut prev = 0.0f32;
        let mut worst = 0.0f32;
        let mut out = vec![0.0f32; 3840];
        let offsets = [0.0f32, 0.0, 40.0, 40.0, 5.0, 320.0, 320.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        for (frame, &ms) in offsets.iter().enumerate() {
            let input: Vec<f32> = (0..3840)
                .map(|i| 0.5 * (2.0 * std::f32::consts::PI * 100.0 * (frame * 1920 + i / 2) as f32 / 48_000.0).sin())
                .collect();
            line.process_frame(&input, ms, &mut out);
            for n in 0..1920 {
                if frame > 0 || n > 0 {
                    worst = worst.max((out[2 * n] - prev).abs());
                }
                prev = out[2 * n];
            }
        }
        // Silence -> 320 ms of tone also starts from the zeroed ring: the step stays bounded.
        assert!(worst < 0.05, "max step {worst} during offset transitions");
    }
}
