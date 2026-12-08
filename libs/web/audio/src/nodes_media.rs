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

        // ALWAYS drain the ring to keep the media element's A/V clock in sync,
        // even when cross-origin tainted!
        if (src_sr - dst_sr).abs() < 1.0 {
            self.ring.pop_planar(&mut tmp_l, &mut tmp_r);
        } else {
            let ratio = src_sr / dst_sr;
            for i in 0..RENDER_QUANTUM_FRAMES {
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
        out.channel_mut(0).copy_from_slice(&tmp_l);
        out.channel_mut(1).copy_from_slice(&tmp_r);
    }
}

/// W3C `MediaStreamAudioSourceNode` DSP state.
pub struct MediaStreamSourceState {
    ring: Arc<AudioSampleRing>,
    enabled: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
}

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
        }
    }

    pub fn process(&mut self, out: &mut AudioBus) {
        out.silence(2);
        let mut tmp_l = [0.0f32; RENDER_QUANTUM_FRAMES];
        let mut tmp_r = [0.0f32; RENDER_QUANTUM_FRAMES];
        self.ring.pop_planar(&mut tmp_l, &mut tmp_r);
        if !self.enabled.load(Ordering::Acquire)
            || self.muted.load(Ordering::Acquire)
            || self.ended.load(Ordering::Acquire)
        {
            return;
        }
        out.channel_mut(0).copy_from_slice(&tmp_l);
        out.channel_mut(1).copy_from_slice(&tmp_r);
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
        self.stereo_scratch.silence(2);
        self.stereo_scratch
            .mix_from(input, ChannelInterpretation::Speakers);
        self.ring
            .push_planar_stereo(self.stereo_scratch.channel(0), self.stereo_scratch.channel(1));
    }
}
