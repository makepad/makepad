//! `DelayNode`: a fractional, linearly interpolated delay line whose output channel count follows
//! the channel count its delayed input had, with the split read/write a cycle-breaking delay uses.

use crate::buffer::AudioBus;
use crate::param::{AudioParamState, AutomationRate, CurveSink};
use crate::{AudioError, MAX_CHANNELS, MAX_DELAY_TIME_SECS, RENDER_QUANTUM_FRAMES as Q};

/// W3C `DelayNode` DSP state.
#[derive(Clone, Debug)]
pub struct DelayNodeState {
    pub delay_time: AudioParamState,
    max_delay_time: f64,
    ring_len: usize,
    max_channels: usize,
    ring: Box<[f32]>,
    write_pos: usize,
    /// Frames written since the node was created (the absolute frame of `write_pos`).
    written: u64,
    /// Input channel count of each quantum still in the ring, indexed by quantum number.
    history: Box<[u8]>,
    /// Channels that may hold non-zero samples somewhere in the ring.
    dirty_channels: usize,
}

impl DelayNodeState {
    pub fn new(
        max_delay_time: f64,
        max_allowed_delay_secs: f64,
        sample_rate: f32,
        max_events: usize,
    ) -> Result<Self, AudioError> {
        // W3C: greater than zero and less than three minutes; a host may cap it lower.
        if !max_delay_time.is_finite()
            || max_delay_time <= 0.0
            || max_delay_time >= MAX_DELAY_TIME_SECS
            || max_delay_time > max_allowed_delay_secs
        {
            return Err(AudioError::NotSupported(format!(
                "maxDelayTime {max_delay_time} must be in (0, {}) seconds",
                max_allowed_delay_secs.min(MAX_DELAY_TIME_SECS)
            )));
        }
        let ring_len = ((max_delay_time * (sample_rate as f64)).ceil() as usize) + Q + 4;
        // Cap per-node ring memory to ~16 MiB (8 channels at 10 s / 48 kHz, up to 32 for short delays).
        let max_ch = (16 * 1024 * 1024 / (ring_len * 4)).clamp(1, MAX_CHANNELS);
        let ring = vec![0.0f32; max_ch * ring_len].into_boxed_slice();
        Ok(Self {
            delay_time: AudioParamState::new(
                0.0,
                0.0,
                max_delay_time as f32,
                AutomationRate::ARate,
                false,
                max_events,
            ),
            max_delay_time,
            ring_len,
            max_channels: max_ch,
            ring,
            write_pos: 0,
            written: 0,
            history: vec![1u8; ring_len / Q + 3].into_boxed_slice(),
            dirty_channels: 1,
        })
    }

    pub fn max_delay_time(&self) -> f64 {
        self.max_delay_time
    }

    /// Normal (non-cycle) processing: this quantum's input is written before it is read, so a
    /// delay under one quantum reads the current input.
    pub fn process(
        &mut self,
        start_frame: u64,
        sample_rate: f32,
        input: &AudioBus,
        delay_mod: Option<&[f32]>,
        out: &mut AudioBus,
        retire_curve: &mut impl CurveSink,
    ) {
        let n = out.frames();
        let delays = self.delays(start_frame, sample_rate, delay_mod, 0.0, n, retire_curve);
        let base = self.written;
        let pos = self.write_pos;
        self.write(input);
        self.read(base, pos, &delays[..n], out);
    }

    /// Cycle-breaking Phase 1: emit a block of delayed samples strictly from prior quanta
    /// (`delayTime` clamped to at least one render quantum of `quantum` frames).
    pub fn read_cycle_output(
        &mut self,
        start_frame: u64,
        sample_rate: f32,
        delay_mod: Option<&[f32]>,
        quantum: usize,
        out: &mut AudioBus,
        retire_curve: &mut impl CurveSink,
    ) {
        let n = out.frames();
        let delays = self.delays(start_frame, sample_rate, delay_mod, quantum as f64, n, retire_curve);
        self.read(self.written, self.write_pos, &delays[..n], out);
    }

    /// Cycle-breaking Phase 2: write this quantum's input into the delay ring.
    pub fn write_cycle_input(&mut self, input: &AudioBus) {
        self.write(input);
    }

    /// Per-frame delays in samples, clamped to `[min, maxDelayTime]`.
    fn delays(
        &mut self,
        start_frame: u64,
        sample_rate: f32,
        delay_mod: Option<&[f32]>,
        min: f64,
        frames: usize,
        retire_curve: &mut impl CurveSink,
    ) -> [f64; Q] {
        let mut d_buf = [0.0f32; Q];
        self.delay_time
            .compute_quantum(start_frame, sample_rate, delay_mod, &mut d_buf[..frames], retire_curve);
        let sr = sample_rate as f64;
        let max = (self.max_delay_time * sr).max(min);
        d_buf.map(|d| (d as f64 * sr).clamp(min, max))
    }

    /// Set the render quantum: a cycle-breaking delay is at least this long, so the line
    /// must hold that much however short `maxDelayTime` is. Call before rendering.
    pub(crate) fn set_quantum(&mut self, frames: usize) {
        let needed = frames + Q + 4;
        if needed <= self.ring_len {
            return;
        }
        self.ring_len = needed;
        self.max_channels = (16 * 1024 * 1024 / (needed * 4)).clamp(1, MAX_CHANNELS);
        self.ring = vec![0.0f32; self.max_channels * needed].into_boxed_slice();
        self.history = vec![1u8; needed / Q + 3].into_boxed_slice();
    }

    /// Append one block of input at the write head and record its channel count, kept per
    /// `Q` frames of the stream.
    fn write(&mut self, input: &AudioBus) {
        let ch = input.channels().min(self.max_channels);
        let n = input.frames();
        let rlen = self.ring_len;
        // Channels the input lacks are written as silence so a later read of them is exact.
        let dirty = self.dirty_channels.max(ch);
        for c in 0..dirty {
            let ring = &mut self.ring[c * rlen..(c + 1) * rlen];
            for i in 0..n {
                ring[(self.write_pos + i) % rlen] = if c < ch { input.channel(c)[i] } else { 0.0 };
            }
        }
        self.dirty_channels = dirty;
        let (first, last) = (self.written / Q as u64, (self.written + n as u64 - 1) / Q as u64);
        let len = self.history.len();
        for slot in first..=last {
            let entry = &mut self.history[slot as usize % len];
            // A slot's first frame starts its count afresh.
            *entry = if slot * Q as u64 >= self.written { ch as u8 } else { (*entry).max(ch as u8) };
        }
        self.write_pos = (self.write_pos + n) % rlen;
        self.written += n as u64;
    }

    /// Read the block whose first frame is absolute frame `base` (ring position `pos`). The
    /// output has the most channels any frame it reads had; frames before the first write are
    /// one channel of silence.
    fn read(&self, base: u64, pos: usize, delays: &[f64], out: &mut AudioBus) {
        let (lo, hi) = delays.iter().fold((f64::MAX, 0.0f64), |(lo, hi), &d| (lo.min(d), hi.max(d)));
        let first = base as i64 - hi.ceil() as i64;
        let last = base as i64 + delays.len() as i64 - 1 - lo.floor() as i64;
        let mut ch = 1usize;
        if last >= 0 {
            let (q0, q1) = (first.max(0) as u64 / Q as u64, last as u64 / Q as u64);
            for q in q0..=q1.min(self.written.saturating_sub(1) / Q as u64) {
                ch = ch.max(self.history[q as usize % self.history.len()] as usize);
            }
        }
        out.silence(ch.min(self.max_channels).min(out.max_channels()));
        let rlen = self.ring_len;
        for (i, &delay) in delays.iter().enumerate() {
            let d_floor = delay.floor() as usize;
            let frac = (delay - d_floor as f64) as f32;
            let idx0 = (pos + i + rlen - d_floor % rlen) % rlen;
            let idx1 = (idx0 + rlen - 1) % rlen;
            for c in 0..out.channels() {
                let ring = &self.ring[c * rlen..(c + 1) * rlen];
                let (s0, s1) = (ring[idx0], ring[idx1]);
                out.channel_mut(c)[i] = s0 + (s1 - s0) * frac;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bus(values: &[f32]) -> AudioBus {
        let mut b = AudioBus::new(MAX_CHANNELS, values.len());
        for (c, &v) in values.iter().enumerate() {
            b.channel_mut(c).fill(v);
        }
        b
    }

    #[test]
    fn output_channels_follow_the_delayed_input() {
        let sr = 32768.0;
        let mut d = DelayNodeState::new(1.0, 10.0, sr, 64).unwrap();
        d.delay_time.set_value((2 * Q) as f32 / sr);
        let mut out = AudioBus::new(MAX_CHANNELS, 1);
        let mut channels = Vec::new();
        let mut firsts = Vec::new();
        for (q, input) in [bus(&[0.5, 0.25]), bus(&[0.5, 0.25]), bus(&[1.0]), bus(&[1.0]), bus(&[1.0])].iter().enumerate() {
            d.process((q * Q) as u64, sr, input, None, &mut out, &mut drop);
            channels.push(out.channels());
            firsts.push((out.channel(0)[0], out.channel(out.channels() - 1)[Q - 1]));
        }
        // Two quanta of nothing (mono), then the stereo input, then mono again. The quantum
        // that reads across the stereo-to-mono boundary keeps both channels.
        assert_eq!(channels, [1, 1, 2, 2, 1], "channel counts");
        assert_eq!(firsts[2], (0.5, 0.25), "first stereo quantum");
        assert_eq!(firsts[4], (1.0, 1.0), "mono input again");

        // A fractional delay below one quantum reads this quantum's own input.
        let mut d = DelayNodeState::new(1.0, 10.0, sr, 64).unwrap();
        d.delay_time.set_value(1.5 / sr);
        let mut ramp = AudioBus::new(MAX_CHANNELS, 1);
        for (i, s) in ramp.channel_mut(0).iter_mut().enumerate() {
            *s = i as f32;
        }
        d.process(0, sr, &ramp, None, &mut out, &mut drop);
        assert_eq!(&out.channel(0)[..4], &[0.0, 0.0, 0.5, 1.5], "interpolated read");
    }

    #[test]
    fn max_delay_time_enforces_180_sec_exclusive_limit_and_single_channel_floor() {
        assert!(matches!(DelayNodeState::new(180.0, 180.0, 48_000.0, 16), Err(AudioError::NotSupported(_))));
        let d = DelayNodeState::new(179.0, 180.0, 48_000.0, 16).unwrap();
        assert_eq!(d.max_channels, 1);
    }
}
