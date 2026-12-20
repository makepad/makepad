//! Media element & media stream WebAudio nodes:
//! - `MediaElementAudioSourceNode` (`MediaElementSourceState`, with CORS taint silence enforcement)
//! - `MediaStreamAudioSourceNode` (`MediaStreamSourceState`)
//! - `MediaStreamAudioDestinationNode` (`MediaStreamDestinationState`)

use crate::buffer::{AudioBus, ChannelInterpretation};
use crate::spsc::AudioSampleRing;
use crate::RENDER_QUANTUM_FRAMES;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// W3C `MediaElementAudioSourceNode` DSP state with strict CORS taint silence enforcement.
pub struct MediaElementSourceState {
    ring: Arc<AudioSampleRing>,
    taint_flag: Arc<AtomicBool>,
    resamp_phase: f64,
    prev_l: f32,
    prev_r: f32,
    curr_l: f32,
    curr_r: f32,
    has_curr: bool,
}

impl MediaElementSourceState {
    pub fn new(ring: Arc<AudioSampleRing>, taint_flag: Arc<AtomicBool>) -> Self {
        Self {
            ring,
            taint_flag,
            resamp_phase: 0.0,
            prev_l: 0.0,
            prev_r: 0.0,
            curr_l: 0.0,
            curr_r: 0.0,
            has_curr: false,
        }
    }

    pub fn process(&mut self, ctx_sample_rate: f32, out: &mut AudioBus) {
        out.silence(2);
        let src_sr = self.ring.sample_rate() as f64;
        let dst_sr = ctx_sample_rate as f64;
        let mut tmp_l = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut tmp_r = [0.0f32; RENDER_QUANTUM_FRAMES];
        let n = out.frames();

        // ALWAYS drain the ring to keep the media element's A/V clock in sync,
        // even when cross-origin tainted!
        if (src_sr - dst_sr).abs() < 1.0 {
            self.ring.pop_planar(&mut tmp_l[..n], &mut tmp_r[..n]);
        } else {
            let ratio = src_sr / dst_sr;
            for i in 0..n {
                if !self.has_curr {
                    let mut sl = [0.0f32; 1];
                    let mut sr = [0.0f32; 1];
                    self.ring.pop_planar(&mut sl, &mut sr);
                    self.curr_l = sl[0];
                    self.curr_r = sr[0];
                    self.has_curr = true;
                }
                while self.resamp_phase >= 1.0 {
                    self.prev_l = self.curr_l;
                    self.prev_r = self.curr_r;
                    let mut sl = [0.0f32; 1];
                    let mut sr = [0.0f32; 1];
                    self.ring.pop_planar(&mut sl, &mut sr);
                    self.curr_l = sl[0];
                    self.curr_r = sr[0];
                    self.resamp_phase -= 1.0;
                }
                let f = self.resamp_phase as f32;
                tmp_l[i] = self.prev_l + (self.curr_l - self.prev_l) * f;
                tmp_r[i] = self.prev_r + (self.curr_r - self.prev_r) * f;
                self.resamp_phase += ratio;
            }
        }

        // Security invariant: zero-leak silence when cross-origin tainted.
        if self.taint_flag.load(Ordering::Acquire) {
            return;
        }
        out.channel_mut(0).copy_from_slice(&tmp_l[..n]);
        out.channel_mut(1).copy_from_slice(&tmp_r[..n]);
    }
}

/// W3C `MediaStreamAudioSourceNode` DSP state.
pub struct MediaStreamSourceState {
    ring: Arc<AudioSampleRing>,
    enabled: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
    /// This node's place in the stream; other nodes may read the same ring.
    cursor: Option<u64>,
    /// Between the two source frames being interpolated, when the rates differ.
    phase: f64,
    prev: [f32; 2],
    next: [f32; 2],
    /// The reader caught up with the writer and waits for [`STREAM_PRIME_FRAMES`].
    starved: bool,
}

/// How far behind the writer a new or lapped reader starts.
const STREAM_BACKLOG_FRAMES: usize = 1024;
/// What a resampling reader that ran dry waits for, so it does not run dry again at once.
const STREAM_PRIME_FRAMES: usize = 512;

impl MediaStreamSourceState {
    pub fn new(
        ring: Arc<AudioSampleRing>,
        enabled: Arc<AtomicBool>,
        muted: Arc<AtomicBool>,
        ended: Arc<AtomicBool>,
    ) -> Self {
        Self {
            ring,
            enabled,
            muted,
            ended,
            cursor: None,
            phase: 0.0,
            prev: [0.0; 2],
            next: [0.0; 2],
            starved: false,
        }
    }

    /// Renders the track at `ctx_sample_rate`; false once it has ended, which leaves the node
    /// with nothing to process.
    pub fn process(&mut self, ctx_sample_rate: f32, out: &mut AudioBus) -> bool {
        out.silence(2);
        if self.ended.load(Ordering::Acquire) {
            return false;
        }
        let mut tmp_l = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut tmp_r = [0.0f32; RENDER_QUANTUM_FRAMES];
        let n = out.frames();
        let ratio = f64::from(self.ring.sample_rate()) / f64::from(ctx_sample_rate);
        if (ratio - 1.0).abs() * f64::from(ctx_sample_rate) < 1.0 {
            self.ring.read_planar_at(&mut self.cursor, STREAM_BACKLOG_FRAMES, &mut tmp_l[..n], &mut tmp_r[..n]);
        } else {
            self.resample(ratio, &mut tmp_l[..n], &mut tmp_r[..n]);
        }
        if self.enabled.load(Ordering::Acquire) && !self.muted.load(Ordering::Acquire) {
            out.channel_mut(0).copy_from_slice(&tmp_l[..n]);
            out.channel_mut(1).copy_from_slice(&tmp_r[..n]);
        }
        true
    }

    /// Linear interpolation at `ratio` source frames per rendered frame. A block the writer
    /// cannot fill yet stays silent and consumes nothing.
    fn resample(&mut self, ratio: f64, out_l: &mut [f32], out_r: &mut [f32]) {
        let needed = (self.phase + ratio * out_l.len() as f64) as usize;
        let wanted = if self.starved { needed + STREAM_PRIME_FRAMES } else { needed };
        self.starved = self.ring.available_at(self.cursor, STREAM_BACKLOG_FRAMES) < wanted;
        if self.starved {
            return;
        }
        let (mut left, mut at, mut len) = (needed, 0, 0);
        let mut src_l = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut src_r = [0.0f32; RENDER_QUANTUM_FRAMES];
        for (l, r) in out_l.iter_mut().zip(out_r.iter_mut()) {
            let f = self.phase as f32;
            *l = self.prev[0] + (self.next[0] - self.prev[0]) * f;
            *r = self.prev[1] + (self.next[1] - self.prev[1]) * f;
            self.phase += ratio;
            while self.phase >= 1.0 && left > 0 {
                if at == len {
                    len = left.min(RENDER_QUANTUM_FRAMES);
                    self.ring.read_planar_at(&mut self.cursor, STREAM_BACKLOG_FRAMES, &mut src_l[..len], &mut src_r[..len]);
                    at = 0;
                }
                self.prev = self.next;
                self.next = [src_l[at], src_r[at]];
                (at, left) = (at + 1, left - 1);
                self.phase -= 1.0;
            }
        }
    }
}

/// W3C `MediaStreamAudioDestinationNode` DSP state.
pub struct MediaStreamDestinationState {
    ring: Arc<AudioSampleRing>,
    stereo_scratch: AudioBus,
}

impl MediaStreamDestinationState {
    pub fn new(ring: Arc<AudioSampleRing>) -> Self {
        Self {
            ring,
            stereo_scratch: AudioBus::new(2, 2),
        }
    }

    pub fn ring(&self) -> &Arc<AudioSampleRing> {
        &self.ring
    }

    pub fn process(&mut self, input: &AudioBus) {
        self.stereo_scratch.set_frames(input.frames());
        self.stereo_scratch.silence(2);
        self.stereo_scratch
            .mix_from(input, ChannelInterpretation::Speakers);
        self.ring
            .push_planar_stereo_overwrite(self.stereo_scratch.channel(0), self.stereo_scratch.channel(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A track at one rate read at others: the ramp comes out at the ratio's slope, a reader
    /// that outruns its writer stays silent, and an ended track has no input.
    #[test]
    fn a_stream_source_resamples_its_track_and_ends_with_it() {
        let flag = |v| Arc::new(AtomicBool::new(v));
        for rate in [32_000.0f32, 44_100.0, 96_000.0] {
            let ring = Arc::new(AudioSampleRing::new(2, 32_768, 48_000));
            let ended = flag(false);
            let mut node = MediaStreamSourceState::new(ring.clone(), flag(true), flag(false), ended.clone());
            let ramp: Vec<f32> = (0..2048).map(|i| i as f32 / 4096.0).collect();
            ring.push_planar_stereo_overwrite(&ramp, &ramp);
            let mut out = AudioBus::new(2, RENDER_QUANTUM_FRAMES);
            assert!(node.process(rate, &mut out));
            assert!(node.process(rate, &mut out));
            let step = 48_000.0 / rate / 4096.0;
            for pair in out.channel(0).windows(2) {
                assert!((pair[1] - pair[0] - step).abs() < 1e-5, "{rate}: {pair:?}");
            }
            for _ in 0..40 {
                node.process(rate, &mut out);
            }
            assert!(out.channel(0).iter().all(|&s| s == 0.0), "{rate}: starved");
            ended.store(true, Ordering::Release);
            assert!(!node.process(rate, &mut out));
        }
    }
}
