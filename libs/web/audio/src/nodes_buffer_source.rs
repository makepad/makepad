//! `AudioBufferSourceNode`: the W3C "playback of AudioBuffer contents" algorithm with sub-sample
//! accurate start/stop, grain durations, and loops entered and wrapped in either direction.

use crate::detmath::DetMath;
use crate::buffer::{AudioBufferData, AudioBus};
use crate::param::{AudioParamState, AutomationRate, CurveSink};
use crate::sched::{time_to_frame, Schedule, Window};
use crate::{Refusal, RENDER_QUANTUM_FRAMES as Q};
use std::sync::Arc;

/// W3C `AudioBufferSourceNode` DSP state.
#[derive(Clone, Debug)]
pub struct AudioBufferSourceState {
    pub buffer: Option<Arc<AudioBufferData>>,
    pub playback_rate: AudioParamState,
    pub detune: AudioParamState,
    pub loop_enabled: bool,
    pub loop_start: f64,
    pub loop_end: f64,
    sched: Schedule,
    offset: f64,
    duration: Option<f64>,
    /// Playhead in buffer frames once playback has begun.
    position: Option<f64>,
    /// The playhead playback began at (the offset after loop clamping), in buffer frames.
    begin: f64,
    /// Buffer frames played so far, counted against `duration`.
    elapsed: f64,
    entered_loop: bool,
}

impl AudioBufferSourceState {
    pub fn new(max_events: usize) -> Self {
        Self {
            buffer: None,
            playback_rate: AudioParamState::new(1.0, -f32::MAX, f32::MAX, AutomationRate::KRate, true, max_events),
            detune: AudioParamState::new(0.0, -f32::MAX, f32::MAX, AutomationRate::KRate, true, max_events),
            loop_enabled: false,
            loop_start: 0.0,
            loop_end: 0.0,
            sched: Schedule::default(),
            offset: 0.0,
            duration: None,
            position: None,
            begin: 0.0,
            elapsed: 0.0,
            entered_loop: false,
        }
    }

    /// Set the buffer once, or take it away. Answers the one before; a second one comes back.
    pub fn set_buffer(
        &mut self,
        buffer: Option<Arc<AudioBufferData>>,
    ) -> Result<Option<Arc<AudioBufferData>>, Arc<AudioBufferData>> {
        match buffer {
            Some(second) if self.buffer.is_some() => Err(second),
            buffer => Ok(std::mem::replace(&mut self.buffer, buffer)),
        }
    }

    pub fn start(&mut self, when: f64, offset: Option<f64>, duration: Option<f64>) -> Result<(), Refusal> {
        if offset.is_some_and(|o| !o.is_finite() || o < 0.0) {
            return Err(Refusal::Range("start offset must be >= 0"));
        }
        if duration.is_some_and(|d| !d.is_finite() || d < 0.0) {
            return Err(Refusal::Range("start duration must be >= 0"));
        }
        self.sched.start(when)?;
        self.offset = offset.unwrap_or(0.0);
        self.duration = duration;
        Ok(())
    }

    pub fn stop(&mut self, when: f64) -> Result<(), Refusal> {
        self.sched.stop(when)
    }

    pub fn is_active_or_pending(&self) -> bool {
        self.sched.is_active_or_pending()
    }

    /// Whether the node played at least part of the last quantum (it was actively processing).
    pub fn playing(&self) -> bool {
        self.sched.playing
    }

    /// `(actualLoopStart, actualLoopEnd)` in buffer frames: the loop points clamped to the
    /// buffer, or the whole buffer when they do not describe a loop.
    fn loop_bounds(&self, buf: &AudioBufferData) -> (f64, f64) {
        let sr = buf.sample_rate() as f64;
        let len = buf.length() as f64;
        let start = time_to_frame(self.loop_start, sr).max(0.0);
        let end = time_to_frame(self.loop_end, sr).min(len);
        if self.loop_end > 0.0 && start < end { (start, end) } else { (0.0, len) }
    }

    /// Process one 128-sample quantum. Returns `true` if `SourceEnded` should fire now.
    pub fn process(
        &mut self,
        start_frame: u64,
        sample_rate: f32,
        rate_mod: Option<&[f32]>,
        detune_mod: Option<&[f32]>,
        out: &mut AudioBus,
        retire_curve: &mut impl CurveSink,
    ) -> bool {
        let mut rate_buf = [1.0f32; Q];
        let mut detune_buf = [0.0f32; Q];
        let n = out.frames();
        self.playback_rate.compute_quantum(start_frame, sample_rate, rate_mod, &mut rate_buf[..n], retire_curve);
        self.detune.compute_quantum(start_frame, sample_rate, detune_mod, &mut detune_buf[..n], retire_curve);
        out.silence(1);
        let sr = sample_rate as f64;
        // A source started without a buffer ends at once, before its start time, and a buffer
        // assigned later never plays.
        if self.buffer.is_none() && self.sched.is_active_or_pending() {
            self.sched.finish();
            return self.sched.finish_quantum(false, false);
        }
        let Some(window) = self.sched.window(start_frame, sr, n) else { return false };
        let Some(buf) = self.buffer.take() else { return false };
        let rate = rate_buf[0] as f64 * (detune_buf[0] as f64 / 1200.0).det_exp2();
        let played = self.render(&buf, window, rate * buf.sample_rate() as f64 / sr, out);
        self.buffer = Some(buf);
        self.sched.finish_quantum(played, window.stops)
    }

    /// Render the window's frames at `step` buffer frames per output frame; answers whether
    /// the source played any frame.
    fn render(&mut self, buf: &AudioBufferData, w: Window, step: f64, out: &mut AudioBus) -> bool {
        let len = buf.length() as f64;
        let buf_sr = buf.sample_rate() as f64;
        let (ls, le) = if self.loop_enabled { self.loop_bounds(buf) } else { (0.0, len) };
        if !self.loop_enabled {
            self.entered_loop = false;
        }
        let duration = self.duration.map(|d| time_to_frame(d, buf_sr));
        let channels = buf.number_of_channels().min(out.max_channels());
        let mut played = false;
        for i in w.first..w.end {
            if duration.is_some_and(|d| self.elapsed >= d) {
                self.sched.finish();
                break;
            }
            let mut pos = match self.position {
                Some(pos) => pos,
                None => {
                    let mut begin = time_to_frame(self.offset, buf_sr);
                    if self.loop_enabled && step >= 0.0 && begin >= le {
                        begin = le;
                    }
                    if self.loop_enabled && step < 0.0 && begin < ls {
                        begin = ls;
                    }
                    if step < 0.0 {
                        begin = begin.min(len);
                    }
                    self.begin = begin;
                    // A start between frames reaches the first frame part-way into the buffer.
                    let lead = w.lead.unwrap_or(0.0) * step;
                    self.elapsed = lead.abs();
                    begin + lead
                }
            };
            if self.loop_enabled {
                if !self.entered_loop
                    && ((self.begin < le && pos >= ls) || (self.begin >= le && pos < le))
                {
                    self.entered_loop = true;
                }
                if self.entered_loop && (pos >= le || pos < ls) {
                    pos = ls + (pos - ls).rem_euclid(le - ls);
                }
            } else if (step > 0.0 && pos >= len) || (step < 0.0 && pos < 0.0) {
                self.sched.finish();
                break;
            }
            if !played {
                out.set_active_channels(channels);
                played = true;
            }
            if pos >= 0.0 && pos < len {
                let wrap = (self.loop_enabled && self.entered_loop).then_some((ls, le));
                for c in 0..channels {
                    out.channel_mut(c)[i] = sample(buf.channel_data(c).unwrap_or(&[]), pos, wrap);
                }
            }
            self.position = Some(pos + step);
            self.elapsed += step.abs();
        }
        played
    }
}

/// Linear interpolation at buffer position `pos` (`0 <= pos < len`). Inside an entered loop the
/// frame after the loop end is the loop start; past the end of a non-looping buffer the last
/// two frames are extrapolated, so a buffer stitched to the next one stays continuous.
fn sample(data: &[f32], pos: f64, wrap: Option<(f64, f64)>) -> f32 {
    let i0 = pos as usize;
    let frac = pos - i0 as f64;
    let s0 = data[i0] as f64;
    if frac == 0.0 {
        return s0 as f32;
    }
    let len = data.len();
    let s1 = match wrap {
        Some((ls, le)) if (i0 + 1) as f64 >= le => data[((i0 + 1) as f64 - (le - ls)).max(0.0) as usize] as f64,
        _ if i0 + 1 < len => data[i0 + 1] as f64,
        _ if len >= 2 => 2.0 * s0 - data[i0 - 1] as f64,
        _ => s0,
    };
    (s0 + (s1 - s0) * frac) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(src: &mut AudioBufferSourceState, quanta: usize) -> (Vec<f32>, Vec<bool>, Vec<usize>) {
        let (mut out, mut ended, mut channels) = (Vec::new(), Vec::new(), Vec::new());
        let mut bus = AudioBus::new(2, 1);
        for q in 0..quanta {
            ended.push(src.process((q * Q) as u64, 44100.0, None, None, &mut bus, &mut drop));
            out.extend_from_slice(bus.channel(0));
            channels.push(if src.playing() { bus.channels() } else { 0 });
        }
        (out, ended, channels)
    }

    fn source(data: &[f32], rate: f32) -> AudioBufferSourceState {
        let mut src = AudioBufferSourceState::new(16);
        src.set_buffer(Some(Arc::new(AudioBufferData::from_planar(44100.0, vec![data.to_vec()]).unwrap()))).unwrap();
        src.playback_rate.set_value(rate);
        src
    }

    #[test]
    fn playback_follows_the_w3c_algorithm() {
        let sr = 44100.0;
        let ramp: Vec<f32> = (1..=8).map(|v| v as f32).collect();
        // Negative rate from an offset at the buffer end: a silent frame, then backwards.
        let mut s = source(&ramp[..4], -1.0);
        s.start(0.0, Some(4.0 / sr), None).unwrap();
        assert_eq!(&render(&mut s, 1).0[..4], &[0.0, 4.0, 3.0, 2.0], "offset at duration");
        // Entering a loop backwards from beyond its end, then wrapping inside it.
        let mut s = source(&ramp, -1.0);
        (s.loop_enabled, s.loop_start, s.loop_end) = (true, 2.0 / sr, 4.0 / sr);
        s.start(0.0, Some(6.0 / sr), None).unwrap();
        assert_eq!(&render(&mut s, 1).0[..6], &[7.0, 6.0, 5.0, 4.0, 3.0, 4.0], "loop entered backwards");
        // A negative loop start clamps to the buffer start.
        let mut s = source(&ramp[..4], -1.0);
        (s.loop_enabled, s.loop_start, s.loop_end) = (true, -1.0 / sr, 2.0 / sr);
        s.start(0.0, Some(3.0 / sr), None).unwrap();
        assert_eq!(&render(&mut s, 1).0[..8], &[4.0, 3.0, 2.0, 1.0, 2.0, 1.0, 2.0, 1.0], "clamped loopStart");
        // Sub-sample start: the first frame reads 0.9 frames into the buffer.
        let mut s = source(&ramp, 1.0);
        s.start(2.1 / sr, None, None).unwrap();
        let out = render(&mut s, 1).0;
        assert_eq!(&out[..5], &[0.0, 0.0, 0.0, 1.9, 2.9], "sub-sample start");
        // A looping grain stops after exactly its duration of buffer content.
        let mut s = source(&ramp[..4], 1.0);
        s.loop_enabled = true;
        s.start(0.0, None, Some(6.0 / sr)).unwrap();
        let (out, ended, _) = render(&mut s, 2);
        assert_eq!(&out[..8], &[1.0, 2.0, 3.0, 4.0, 1.0, 2.0, 0.0, 0.0], "grain with loop");
        assert_eq!(ended, [true, false], "ended fires once, in the quantum it stops");
        // The output has the buffer's channels while playing, then one silent channel.
        let mut s = source(&vec![0.5; 2 * Q], 1.0);
        s.start(0.0, None, None).unwrap();
        let (_, ended, channels) = render(&mut s, 4);
        assert_eq!((channels, ended), (vec![1, 1, 0, 0], vec![false, false, true, false]), "end of buffer");
        // Started without a buffer: ended fires at once and nothing ever plays.
        let mut s = AudioBufferSourceState::new(16);
        s.start(1.0, None, None).unwrap();
        assert_eq!(render(&mut s, 2).1, [true, false], "null buffer ends immediately");
        assert!(!s.is_active_or_pending());
    }
}
