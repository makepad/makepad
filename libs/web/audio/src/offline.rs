//! Deterministic offline rendering engine backing W3C `OfflineAudioContext`.

use crate::buffer::AudioBufferData;
use crate::engine::GraphEvent;
use crate::graph::AudioGraph;
use crate::{
    AudioContextState, AudioError, AudioLimits, WebAudioPolicy, MAX_CHANNELS, MAX_SAMPLE_RATE,
    MIN_SAMPLE_RATE, RENDER_QUANTUM_FRAMES,
};

/// Result of stepping an [`OfflineRenderEngine`] by up to `max_quanta`.
#[derive(Debug)]
pub enum OfflineStepResult {
    InProgress,
    Suspended { frame: u64 },
    Completed(AudioBufferData),
}

/// Deterministic offline rendering engine backing W3C `OfflineAudioContext`.
pub struct OfflineRenderEngine {
    /// Embedding-owned worklet scope. It outlives rendering (a finished context still constructs
    /// processors and answers on their ports) and drops with the engine.
    pub worklet_scope: Option<Box<dyn std::any::Any + Send>>,
    graph: AudioGraph,
    channels: usize,
    length: usize,
    sample_rate: f32,
    state: AudioContextState,
    started: bool,
    suspends: Vec<u64>,
    rendered: Vec<Vec<f32>>,
    frames_written: usize,
    quantum_scratch: Vec<[f32; RENDER_QUANTUM_FRAMES]>,
}

impl OfflineRenderEngine {
    /// Construct an `OfflineRenderEngine` checking `WebAudioPolicy` opt-in.
    pub fn new_with_policy(
        number_of_channels: usize,
        length: usize,
        sample_rate: f32,
        limits: AudioLimits,
        policy: WebAudioPolicy,
    ) -> Result<Self, AudioError> {
        if policy == WebAudioPolicy::Disabled {
            return Err(AudioError::NotSupported(
                "WebAudio is disabled by runtime opt-in policy".into(),
            ));
        }
        Self::new(number_of_channels, length, sample_rate, limits)
    }

    /// Construct an `OfflineRenderEngine` (validates channels, length, sample rate, and byte quota).
    pub fn new(
        number_of_channels: usize,
        length: usize,
        sample_rate: f32,
        limits: AudioLimits,
    ) -> Result<Self, AudioError> {
        if number_of_channels == 0 || number_of_channels > MAX_CHANNELS {
            return Err(AudioError::NotSupported(format!(
                "invalid OfflineAudioContext channel count {number_of_channels}"
            )));
        }
        if length == 0 {
            return Err(AudioError::NotSupported(
                "OfflineAudioContext length must be > 0".into(),
            ));
        }
        if length > limits.max_offline_frames {
            return Err(AudioError::QuotaExceeded(format!(
                "OfflineAudioContext length {length} exceeds limit {}",
                limits.max_offline_frames
            )));
        }
        if !sample_rate.is_finite()
            || !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate)
        {
            return Err(AudioError::NotSupported(format!(
                "invalid OfflineAudioContext sampleRate {sample_rate}"
            )));
        }
        let bytes = number_of_channels
            .checked_mul(length)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| {
                AudioError::QuotaExceeded("OfflineAudioContext buffer overflow".into())
            })?;
        if bytes > limits.max_decoded_buffer_bytes {
            return Err(AudioError::QuotaExceeded(format!(
                "OfflineAudioContext buffer bytes {bytes} exceeds limit {}",
                limits.max_decoded_buffer_bytes
            )));
        }
        let graph = AudioGraph::new(sample_rate, number_of_channels, limits, None, None);
        Ok(Self {
            worklet_scope: None,
            graph,
            channels: number_of_channels,
            length,
            sample_rate,
            state: AudioContextState::Suspended,
            started: false,
            suspends: Vec::new(),
            rendered: vec![Vec::with_capacity(length); number_of_channels],
            frames_written: 0,
            quantum_scratch: vec![[0.0f32; RENDER_QUANTUM_FRAMES]; number_of_channels],
        })
    }

    pub fn graph(&self) -> &AudioGraph {
        &self.graph
    }

    pub fn graph_mut(&mut self) -> &mut AudioGraph {
        &mut self.graph
    }

    pub fn length(&self) -> usize {
        self.length
    }

    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    pub fn number_of_channels(&self) -> usize {
        self.channels
    }

    pub fn state(&self) -> AudioContextState {
        self.state
    }

    pub fn current_frame(&self) -> u64 {
        self.graph.current_frame()
    }

    pub fn current_time(&self) -> f64 {
        self.graph.current_time()
    }

    pub fn drain_events(&mut self) -> Vec<GraphEvent> {
        self.graph.drain_offline_events()
    }

    /// Schedule a W3C `OfflineAudioContext.suspend(suspendTime)` quantum boundary.
    pub fn add_suspend(&mut self, suspend_time: f64) -> Result<u64, AudioError> {
        if !suspend_time.is_finite() || suspend_time < 0.0 {
            return Err(AudioError::InvalidState(
                "suspend time must be finite and >= 0".into(),
            ));
        }
        let dur = self.length as f64 / self.sample_rate as f64;
        if suspend_time >= dur {
            return Err(AudioError::InvalidState(
                "suspend time must be less than OfflineAudioContext duration".into(),
            ));
        }
        // W3C: the time is quantized and rounded up to the render quantum.
        let q = RENDER_QUANTUM_FRAMES as u64;
        let frame = (suspend_time * self.sample_rate as f64) as u64;
        let frame = frame.div_ceil(q) * q;
        if self.started && frame <= self.graph.current_frame() {
            return Err(AudioError::InvalidState(
                "suspend time is in the past".into(),
            ));
        }
        if self.suspends.contains(&frame) {
            return Err(AudioError::InvalidState(
                "duplicate OfflineAudioContext suspend time".into(),
            ));
        }
        self.suspends.push(frame);
        self.suspends.sort_unstable();
        Ok(frame)
    }

    /// Begin rendering (`OfflineAudioContext.startRendering()`).
    pub fn start_rendering(&mut self) -> Result<(), AudioError> {
        if self.started {
            return Err(AudioError::InvalidState(
                "startRendering() has already been called".into(),
            ));
        }
        self.started = true;
        self.state = AudioContextState::Running;
        Ok(())
    }

    /// Resume after a scheduled `suspend(t)` boundary (`OfflineAudioContext.resume()`).
    pub fn resume(&mut self) -> Result<(), AudioError> {
        if !self.started {
            return Err(AudioError::InvalidState(
                "cannot resume OfflineAudioContext before startRendering()".into(),
            ));
        }
        if self.state == AudioContextState::Closed {
            return Err(AudioError::InvalidState(
                "OfflineAudioContext rendering already completed".into(),
            ));
        }
        self.state = AudioContextState::Running;
        Ok(())
    }

    /// Advance up to `max_quanta` render quanta, yielding cleanly on `suspend(t)` or completion.
    pub fn step_quanta(&mut self, max_quanta: usize) -> OfflineStepResult {
        if self.state != AudioContextState::Running {
            return OfflineStepResult::InProgress;
        }
        // A page turn may render thousands of native DSP quanta. For scripted
        // graphs, yield at a quantum boundary after one block's worth of wall
        // time so a long export continues to service page and message tasks.
        let slice = self.worklet_scope.as_ref().map(|_| {
            let quantum = std::time::Duration::from_secs_f64(RENDER_QUANTUM_FRAMES as f64 / self.sample_rate as f64);
            (std::time::Instant::now(), quantum)
        });
        for _ in 0..max_quanta.max(1) {
            let cur_frame = self.graph.current_frame();
            if let Some(&next_susp) = self.suspends.first() {
                if cur_frame == next_susp {
                    self.suspends.remove(0);
                    self.state = AudioContextState::Suspended;
                    return OfflineStepResult::Suspended { frame: cur_frame };
                }
            }
            if self.frames_written >= self.length {
                return self.finish();
            }

            {
                let mut refs: Vec<&mut [f32; RENDER_QUANTUM_FRAMES]> =
                    self.quantum_scratch.iter_mut().collect();
                self.graph.render_quantum(&mut refs);
            }
            let take = (self.length - self.frames_written).min(RENDER_QUANTUM_FRAMES);
            for c in 0..self.channels {
                self.rendered[c].extend_from_slice(&self.quantum_scratch[c][..take]);
            }
            self.frames_written += take;

            if self.frames_written >= self.length {
                return self.finish();
            }
            if slice.is_some_and(|(start, quantum)| start.elapsed() >= quantum) { break; }
        }
        OfflineStepResult::InProgress
    }

    fn finish(&mut self) -> OfflineStepResult {
        self.state = AudioContextState::Closed;
        self.graph.finish_offline_worklets();
        let channels = std::mem::take(&mut self.rendered);
        OfflineStepResult::Completed(AudioBufferData::from_planar(self.sample_rate, channels)
            .expect("validated offline buffer"))
    }

    /// Convenience helper: start (if not started) and render through to completion (no suspends).
    pub fn render_to_completion(&mut self) -> Result<AudioBufferData, AudioError> {
        if !self.started {
            self.start_rendering()?;
        }
        loop {
            match self.step_quanta(4096) {
                OfflineStepResult::InProgress => {}
                OfflineStepResult::Suspended { frame } => {
                    return Err(AudioError::InvalidState(format!(
                        "OfflineAudioContext suspended at frame {frame}"
                    )));
                }
                OfflineStepResult::Completed(buf) => return Ok(buf),
            }
        }
    }
}
