//! Deterministic offline rendering engine backing W3C `OfflineAudioContext`.

use crate::buffer::AudioBufferData;
use crate::engine::{GraphCommand, GraphEvent};
use crate::graph::AudioGraph;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use crate::{
    AudioContextState, AudioError, AudioLimits, WebAudioPolicy, MAX_CHANNELS, MAX_SAMPLE_RATE,
    MIN_SAMPLE_RATE, RENDER_QUANTUM_FRAMES,
};

/// Result of stepping an [`OfflineRenderEngine`] by up to `max_quanta`.
#[derive(Debug)]
pub enum OfflineStepResult {
    InProgress,
    Suspended { frame: u64 },
    /// A queued chunk finished and more of the context remains.
    Chunk(AudioBufferData),
    /// The last chunk of a finite context finished; the context is closed.
    Completed(AudioBufferData),
}

/// Deterministic offline rendering engine backing W3C `OfflineAudioContext`.
pub struct OfflineRenderEngine {
    /// Embedding-owned worklet scope. It outlives rendering (a finished context still constructs
    /// processors and answers on their ports) and drops with the engine.
    pub worklet_scope: Option<Box<dyn std::any::Any + Send>>,
    graph: AudioGraph,
    channels: usize,
    /// Frames the context renders in all; `None` renders for as long as it is asked to.
    length: Option<usize>,
    sample_rate: f32,
    state: AudioContextState,
    started: bool,
    suspends: Vec<u64>,
    /// The chunk being rendered.
    rendered: Vec<Vec<f32>>,
    frames_written: usize,
    /// Lengths of the chunks asked for and not yet delivered, oldest first.
    pending: std::collections::VecDeque<usize>,
    /// Frames of all chunks asked for so far.
    committed: usize,
    /// Raised by a node that needs its host before rendering goes on.
    yield_flag: Option<Arc<AtomicBool>>,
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
        Self::with_length(number_of_channels, Some(length), sample_rate, limits)
    }

    /// An engine with no length of its own, rendered a chunk at a time until closed.
    pub fn new_unbounded(
        number_of_channels: usize,
        sample_rate: f32,
        limits: AudioLimits,
    ) -> Result<Self, AudioError> {
        Self::with_length(number_of_channels, None, sample_rate, limits)
    }

    fn with_length(
        number_of_channels: usize,
        length: Option<usize>,
        sample_rate: f32,
        limits: AudioLimits,
    ) -> Result<Self, AudioError> {
        if number_of_channels == 0 || number_of_channels > MAX_CHANNELS {
            return Err(AudioError::NotSupported(format!(
                "invalid OfflineAudioContext channel count {number_of_channels}"
            )));
        }
        if length == Some(0) {
            return Err(AudioError::NotSupported(
                "OfflineAudioContext length must be > 0".into(),
            ));
        }
        if let Some(length) = length.filter(|&l| l > limits.max_offline_frames) {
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
        if let Some(length) = length {
            check_bytes(number_of_channels, length, &limits)?;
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
            rendered: vec![Vec::new(); number_of_channels],
            frames_written: 0,
            pending: Default::default(),
            committed: 0,
            yield_flag: None,
            quantum_scratch: vec![[0.0f32; RENDER_QUANTUM_FRAMES]; number_of_channels],
        })
    }

    pub fn graph(&self) -> &AudioGraph {
        &self.graph
    }

    pub fn graph_mut(&mut self) -> &mut AudioGraph {
        &mut self.graph
    }

    /// Apply a graph change synchronously on the rendering thread. The realtime
    /// renderer's SetRunning and Close commands leave offline context state alone.
    pub fn apply_command(&mut self, cmd: GraphCommand) {
        self.graph.apply_command(cmd, false);
    }

    pub fn length(&self) -> Option<usize> {
        self.length
    }

    /// Set the render quantum (W3C `renderSizeHint`). Call before adding nodes.
    pub fn set_quantum(&mut self, frames: usize) {
        self.graph.set_quantum(frames);
    }

    /// A flag that, once raised during a block, ends the current [`Self::step_quanta`] after it.
    pub fn yield_flag(&mut self) -> Arc<AtomicBool> {
        self.yield_flag.get_or_insert_with(Default::default).clone()
    }

    /// Whether a chunk is waiting to be rendered.
    pub fn has_queued_render(&self) -> bool {
        !self.pending.is_empty()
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
        if self.length.is_some_and(|l| suspend_time >= l as f64 / self.sample_rate as f64) {
            return Err(AudioError::InvalidState(
                "suspend time must be less than OfflineAudioContext duration".into(),
            ));
        }
        // W3C: the time is quantized and rounded up to the render quantum.
        let q = self.graph.quantum() as u64;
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
        self.queue_render(None)
    }

    /// Ask for the next chunk: `frames` rounded up to a whole quantum, or by default all that
    /// remains of a finite context and one quantum of an unbounded one.
    pub fn queue_render(&mut self, frames: Option<usize>) -> Result<(), AudioError> {
        if self.state == AudioContextState::Closed {
            return Err(AudioError::InvalidState("OfflineAudioContext is closed".into()));
        }
        let remaining = self.length.map_or(usize::MAX, |l| l - self.committed);
        if remaining == 0 {
            return Err(AudioError::InvalidState(
                "every frame of the OfflineAudioContext is already being rendered".into(),
            ));
        }
        let quantum = self.graph.quantum();
        let chunk = match frames {
            Some(0) => return Err(AudioError::NotSupported("cannot render an empty chunk".into())),
            Some(frames) => frames.div_ceil(quantum).saturating_mul(quantum),
            None if self.length.is_none() => quantum,
            None => remaining,
        }
        .min(remaining);
        check_bytes(self.channels, chunk, self.graph.limits())?;
        self.pending.push_back(chunk);
        self.committed = self.committed.saturating_add(chunk);
        if !self.started {
            self.started = true;
            self.state = AudioContextState::Running;
        }
        Ok(())
    }

    /// Stop for good: queued chunks and scheduled suspends are dropped.
    pub fn close(&mut self) {
        self.pending.clear();
        self.suspends.clear();
        self.rendered.iter_mut().for_each(|channel| *channel = Vec::new());
        self.state = AudioContextState::Closed;
        self.graph.finish_offline_worklets();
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

    /// Advance up to `max_quanta` render blocks, yielding cleanly on `suspend(t)`, the end of a
    /// chunk or completion. Idle while no chunk is queued.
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
            let Some(&chunk) = self.pending.front() else {
                break;
            };
            let cur_frame = self.graph.current_frame();
            if let Some(&next_susp) = self.suspends.first() {
                if cur_frame == next_susp {
                    self.suspends.remove(0);
                    self.state = AudioContextState::Suspended;
                    return OfflineStepResult::Suspended { frame: cur_frame };
                }
            }
            let done = self.rendered.first().map_or(0, Vec::len);
            if done == 0 {
                for channel in &mut self.rendered {
                    channel.reserve_exact(chunk);
                }
            }
            let frames = {
                let mut refs: Vec<&mut [f32; RENDER_QUANTUM_FRAMES]> =
                    self.quantum_scratch.iter_mut().collect();
                self.graph.render_quantum(&mut refs)
            };
            // Only a finite context's last chunk can end inside a quantum.
            let take = (chunk - done).min(frames);
            for c in 0..self.channels {
                self.rendered[c].extend_from_slice(&self.quantum_scratch[c][..take]);
            }
            self.frames_written += take;

            if done + take >= chunk {
                return self.deliver();
            }
            if self.yield_flag.as_ref().is_some_and(|flag| flag.swap(false, Ordering::AcqRel)) {
                break;
            }
            if slice.is_some_and(|(start, quantum)| start.elapsed() >= quantum) { break; }
        }
        OfflineStepResult::InProgress
    }

    fn deliver(&mut self) -> OfflineStepResult {
        self.pending.pop_front();
        let channels = self.rendered.iter_mut().map(std::mem::take).collect();
        let buffer = AudioBufferData::from_planar(self.sample_rate, channels)
            .expect("validated offline buffer");
        if self.length.is_some_and(|l| self.frames_written >= l) {
            self.state = AudioContextState::Closed;
            self.graph.finish_offline_worklets();
            return OfflineStepResult::Completed(buffer);
        }
        OfflineStepResult::Chunk(buffer)
    }

    /// Convenience helper: start (if not started) and render through to completion (no suspends).
    pub fn render_to_completion(&mut self) -> Result<AudioBufferData, AudioError> {
        if !self.started {
            self.start_rendering()?;
        }
        loop {
            match self.step_quanta(4096) {
                OfflineStepResult::InProgress if self.has_queued_render() => {}
                OfflineStepResult::InProgress | OfflineStepResult::Chunk(_) => {
                    return Err(AudioError::InvalidState(
                        "OfflineAudioContext is being rendered in chunks".into(),
                    ));
                }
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

fn check_bytes(channels: usize, frames: usize, limits: &AudioLimits) -> Result<(), AudioError> {
    let bytes = channels.checked_mul(frames).and_then(|n| n.checked_mul(4));
    match bytes {
        Some(bytes) if bytes <= limits.max_decoded_buffer_bytes => Ok(()),
        _ => Err(AudioError::QuotaExceeded(format!(
            "OfflineAudioContext buffer of {frames} frames exceeds limit {} bytes",
            limits.max_decoded_buffer_bytes
        ))),
    }
}
