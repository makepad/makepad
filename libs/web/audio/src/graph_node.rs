//! Graph node descriptors (`NodeId`, `ParamIndex`, `EdgeTarget`, `GraphEdge`, `NodeSpec`,
//! `NodeKind`, `GraphNode`) allocated off the audio thread.

use crate::buffer::{AudioBus, ChannelCountMode, ChannelInterpretation};
use crate::nodes_convolver::ConvolverNodeState;
use crate::nodes_filter::{BiquadFilterState, DelayNodeState, IirFilterState};
use crate::nodes_fx::{
    AnalyserNodeState, ChannelMergerState, ChannelSplitterState, DynamicsCompressorState,
    GainNodeState, WaveShaperState,
};
use crate::nodes_media::{
    MediaElementSourceState, MediaStreamDestinationState, MediaStreamSourceState,
};
use crate::nodes_source::{AudioBufferSourceState, ConstantSourceState, OscillatorState};
use crate::nodes_spatial::{PannerNodeState, StereoPannerState};
use crate::param::AudioParamState;
use crate::spsc::AudioSampleRing;
use crate::worklet::{WorkletNodeState, WorkletParameter, WorkletProcessorBridge};
use crate::{AudioError, AudioLimits, MAX_CHANNELS, RENDER_QUANTUM_FRAMES};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// Stable node slot identifier within an [`crate::graph::AudioGraph`]. Slot `0` is always `AudioDestinationNode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub u32);

impl NodeId {
    pub const DESTINATION: Self = Self(0);
}

/// Per-node `AudioParam` slot index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ParamIndex(pub u8);

/// Destination endpoint of an audio graph edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EdgeTarget {
    NodeInput { node: NodeId, input: u8 },
    Param { node: NodeId, param: ParamIndex },
}

/// Directed audio connection from `(src_node, src_output)` to an input port or `AudioParam`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GraphEdge {
    pub src_node: NodeId,
    pub src_output: u8,
    pub target: EdgeTarget,
}

/// Declarative specification used to instantiate a graph node.
pub enum NodeSpec {
    Worklet {
        number_of_inputs: usize,
        /// A single zero on a 1-in/1-out node derives its output width from its input.
        output_channels: Vec<usize>,
        parameters: Vec<WorkletParameter>,
        processor: Box<dyn WorkletProcessorBridge>,
    },
    Gain,
    Oscillator,
    AudioBufferSource,
    ConstantSource,
    BiquadFilter,
    IirFilter {
        feedforward: Vec<f64>,
        feedback: Vec<f64>,
    },
    Delay {
        max_delay_time: f64,
    },
    StereoPanner,
    Panner,
    DynamicsCompressor,
    WaveShaper,
    Convolver,
    ChannelSplitter {
        num_outputs: usize,
    },
    ChannelMerger {
        num_inputs: usize,
    },
    Analyser {
        tap_ring: Arc<AudioSampleRing>,
    },
    MediaElementSource {
        ring: Arc<AudioSampleRing>,
        taint_flag: Arc<AtomicBool>,
    },
    MediaStreamSource {
        ring: Arc<AudioSampleRing>,
        enabled: Arc<AtomicBool>,
        muted: Arc<AtomicBool>,
        ended: Arc<AtomicBool>,
    },
    MediaStreamDestination {
        ring: Arc<AudioSampleRing>,
    },
}

/// Concrete DSP state owned by each graph node.
pub enum NodeKind {
    Worklet(WorkletNodeState),
    Destination { max_channels: usize },
    Gain(GainNodeState),
    Oscillator(OscillatorState),
    AudioBufferSource(AudioBufferSourceState),
    ConstantSource(ConstantSourceState),
    BiquadFilter(BiquadFilterState),
    IirFilter(IirFilterState),
    Delay(DelayNodeState),
    StereoPanner(StereoPannerState),
    Panner(PannerNodeState),
    DynamicsCompressor(DynamicsCompressorState),
    WaveShaper(WaveShaperState),
    Convolver(ConvolverNodeState),
    ChannelSplitter(ChannelSplitterState),
    ChannelMerger(ChannelMergerState),
    Analyser(AnalyserNodeState),
    MediaElementSource(MediaElementSourceState),
    MediaStreamSource(MediaStreamSourceState),
    MediaStreamDestination(MediaStreamDestinationState),
}

impl NodeKind {
    pub fn num_inputs(&self) -> usize {
        match self {
            Self::Worklet(w) => w.number_of_inputs,
            Self::Oscillator(_)
            | Self::AudioBufferSource(_)
            | Self::ConstantSource(_)
            | Self::MediaElementSource(_)
            | Self::MediaStreamSource(_) => 0,
            Self::ChannelMerger(m) => m.num_inputs,
            _ => 1,
        }
    }

    pub fn num_outputs(&self) -> usize {
        match self {
            Self::Worklet(w) => w.output_channels.len(),
            Self::Destination { .. } | Self::MediaStreamDestination(_) => 0,
            Self::ChannelSplitter(s) => s.num_outputs,
            _ => 1,
        }
    }

    pub fn num_params(&self) -> usize {
        match self {
            Self::Worklet(w) => w.num_params(),
            Self::Gain(_)
            | Self::ConstantSource(_)
            | Self::Delay(_)
            | Self::StereoPanner(_) => 1,
            Self::Oscillator(_) | Self::AudioBufferSource(_) => 2,
            Self::BiquadFilter(_) => 4,
            Self::DynamicsCompressor(_) => 5,
            Self::Panner(_) => 6,
            _ => 0,
        }
    }

    pub fn param_mut(&mut self, index: ParamIndex) -> Option<&mut AudioParamState> {
        match (self, index.0) {
            (Self::Worklet(w), i) => w.param_mut(i as usize),
            (Self::Gain(n), 0) => Some(&mut n.gain),
            (Self::Oscillator(n), 0) => Some(&mut n.frequency),
            (Self::Oscillator(n), 1) => Some(&mut n.detune),
            (Self::AudioBufferSource(n), 0) => Some(&mut n.playback_rate),
            (Self::AudioBufferSource(n), 1) => Some(&mut n.detune),
            (Self::ConstantSource(n), 0) => Some(&mut n.offset),
            (Self::BiquadFilter(n), 0) => Some(&mut n.frequency),
            (Self::BiquadFilter(n), 1) => Some(&mut n.detune),
            (Self::BiquadFilter(n), 2) => Some(&mut n.q),
            (Self::BiquadFilter(n), 3) => Some(&mut n.gain),
            (Self::Delay(n), 0) => Some(&mut n.delay_time),
            (Self::StereoPanner(n), 0) => Some(&mut n.pan),
            (Self::Panner(n), 0) => Some(&mut n.position_x),
            (Self::Panner(n), 1) => Some(&mut n.position_y),
            (Self::Panner(n), 2) => Some(&mut n.position_z),
            (Self::Panner(n), 3) => Some(&mut n.orientation_x),
            (Self::Panner(n), 4) => Some(&mut n.orientation_y),
            (Self::Panner(n), 5) => Some(&mut n.orientation_z),
            (Self::DynamicsCompressor(n), 0) => Some(&mut n.threshold),
            (Self::DynamicsCompressor(n), 1) => Some(&mut n.knee),
            (Self::DynamicsCompressor(n), 2) => Some(&mut n.ratio),
            (Self::DynamicsCompressor(n), 3) => Some(&mut n.attack),
            (Self::DynamicsCompressor(n), 4) => Some(&mut n.release),
            _ => None,
        }
    }

    pub fn is_delay(&self) -> bool {
        matches!(self, Self::Delay(_))
    }

    /// The node's tail once its inputs stop actively processing.
    pub fn tail(&self, sample_rate: f32) -> Tail {
        match self {
            Self::Delay(d) => Tail::Frames(
                (d.max_delay_time() * sample_rate as f64).ceil() as u64 + RENDER_QUANTUM_FRAMES as u64,
            ),
            Self::Convolver(c) => match c.tail_frames() {
                0 => Tail::None,
                n => Tail::Frames(n),
            },
            Self::BiquadFilter(_) | Self::IirFilter(_) | Self::DynamicsCompressor(_) | Self::Panner(_) => {
                Tail::Ringing
            }
            Self::WaveShaper(w) => match w.tail_frames() {
                0 => Tail::None,
                n => Tail::Frames(n),
            },
            _ => Tail::None,
        }
    }

    pub fn is_sink(&self) -> bool {
        matches!(
            self,
            Self::Destination { .. }
                | Self::Analyser(_)
                | Self::MediaStreamDestination(_)
        )
    }

    pub fn is_active_scheduled_source(&self) -> bool {
        match self {
            Self::Worklet(w) => w.is_callable(),
            Self::Oscillator(n) => n.is_active_or_pending(),
            Self::AudioBufferSource(n) => n.is_active_or_pending(),
            Self::ConstantSource(n) => n.is_active_or_pending(),
            _ => false,
        }
    }
}

/// Graph node slot with pre-allocated planar input/output buses and param modulation scratch.
pub struct GraphNode {
    pub id: NodeId,
    pub kind: NodeKind,
    pub channel_count: usize,
    pub channel_count_mode: ChannelCountMode,
    pub channel_interpretation: ChannelInterpretation,
    pub channel_config_fixed: bool,
    pub max_channel_count: usize,
    pub inputs: Vec<AudioBus>,
    pub outputs: Vec<AudioBus>,
    pub param_mod: Vec<[f32; RENDER_QUANTUM_FRAMES]>,
    pub param_has_mod: Vec<bool>,
    /// Whether the node was actively processing in the last rendered quantum (W3C §AudioNode
    /// lifetime). A node that is not outputs a single channel of silence.
    pub active: bool,
    /// Frames a tail node keeps actively processing after its inputs stopped.
    pub tail_left: u64,
    /// Per input: whether any actively processing node is connected to it this quantum.
    pub input_active: Vec<bool>,
}

/// How long a node keeps actively processing after its inputs stop (W3C tail-time reference).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tail {
    /// No tail: active exactly while an input is.
    None,
    /// A fixed tail in frames (a delay line, an impulse response).
    Frames(u64),
    /// A recursive filter: active until its output decays to silence.
    Ringing,
}

impl GraphNode {
    /// Allocate a `Destination` node (always `NodeId::DESTINATION`).
    pub fn new_destination(channels: usize) -> Self {
        let ch = channels.clamp(1, MAX_CHANNELS);
        Self {
            id: NodeId::DESTINATION,
            kind: NodeKind::Destination { max_channels: ch },
            channel_count: ch,
            channel_count_mode: ChannelCountMode::Explicit,
            channel_interpretation: ChannelInterpretation::Speakers,
            channel_config_fixed: false,
            max_channel_count: ch,
            inputs: vec![AudioBus::new(ch, ch)],
            outputs: Vec::new(),
            param_mod: Vec::new(),
            param_has_mod: Vec::new(),
            active: false,
            tail_left: 0,
            input_active: vec![false],
        }
    }

    /// Construct a node from a [`NodeSpec`] on the caller/JS thread (zero audio-thread alloc).
    pub fn from_spec(
        id: NodeId,
        spec: NodeSpec,
        sample_rate: f32,
        limits: &AudioLimits,
    ) -> Result<Self, AudioError> {
        let max_ev = limits.max_automation_events;
        let (kind, ch_count, ch_mode, ch_interp, fixed, max_in_ch, max_out_ch) = match spec {
            NodeSpec::Worklet { number_of_inputs, output_channels, parameters, processor } => (
                NodeKind::Worklet(WorkletNodeState::new(
                    number_of_inputs, output_channels, parameters, processor, max_ev,
                )?),
                2,
                ChannelCountMode::Max,
                ChannelInterpretation::Speakers,
                false,
                MAX_CHANNELS,
                MAX_CHANNELS,
            ),
            NodeSpec::Gain => (
                NodeKind::Gain(GainNodeState::new(max_ev)),
                2,
                ChannelCountMode::Max,
                ChannelInterpretation::Speakers,
                false,
                MAX_CHANNELS,
                MAX_CHANNELS,
            ),
            NodeSpec::Oscillator => (
                NodeKind::Oscillator(OscillatorState::new(sample_rate, max_ev)),
                2,
                ChannelCountMode::Max,
                ChannelInterpretation::Speakers,
                false,
                1,
                1,
            ),
            NodeSpec::AudioBufferSource => (
                NodeKind::AudioBufferSource(AudioBufferSourceState::new(max_ev)),
                2,
                ChannelCountMode::Max,
                ChannelInterpretation::Speakers,
                false,
                1,
                MAX_CHANNELS,
            ),
            NodeSpec::ConstantSource => (
                NodeKind::ConstantSource(ConstantSourceState::new(max_ev)),
                2,
                ChannelCountMode::Max,
                ChannelInterpretation::Speakers,
                false,
                1,
                1,
            ),
            NodeSpec::BiquadFilter => (
                NodeKind::BiquadFilter(BiquadFilterState::new(sample_rate, max_ev)),
                2,
                ChannelCountMode::Max,
                ChannelInterpretation::Speakers,
                false,
                MAX_CHANNELS,
                MAX_CHANNELS,
            ),
            NodeSpec::IirFilter {
                feedforward,
                feedback,
            } => (
                NodeKind::IirFilter(IirFilterState::new(&feedforward, &feedback, sample_rate)?),
                2,
                ChannelCountMode::Max,
                ChannelInterpretation::Speakers,
                false,
                MAX_CHANNELS,
                MAX_CHANNELS,
            ),
            NodeSpec::Delay { max_delay_time } => (
                NodeKind::Delay(DelayNodeState::new(
                    max_delay_time,
                    limits.max_delay_time_secs,
                    sample_rate,
                    max_ev,
                )?),
                2,
                ChannelCountMode::Max,
                ChannelInterpretation::Speakers,
                false,
                MAX_CHANNELS,
                MAX_CHANNELS,
            ),
            NodeSpec::StereoPanner => (
                NodeKind::StereoPanner(StereoPannerState::new(max_ev)),
                2,
                ChannelCountMode::ClampedMax,
                ChannelInterpretation::Speakers,
                false,
                2,
                2,
            ),
            NodeSpec::Panner => (
                NodeKind::Panner(PannerNodeState::new(max_ev)),
                2,
                ChannelCountMode::ClampedMax,
                ChannelInterpretation::Speakers,
                false,
                2,
                2,
            ),
            NodeSpec::DynamicsCompressor => (
                NodeKind::DynamicsCompressor(DynamicsCompressorState::new(sample_rate, max_ev)),
                2,
                ChannelCountMode::ClampedMax,
                ChannelInterpretation::Speakers,
                false,
                2,
                2,
            ),
            NodeSpec::WaveShaper => (
                NodeKind::WaveShaper(WaveShaperState::new()),
                2,
                ChannelCountMode::Max,
                ChannelInterpretation::Speakers,
                false,
                MAX_CHANNELS,
                MAX_CHANNELS,
            ),
            NodeSpec::Convolver => (
                NodeKind::Convolver(ConvolverNodeState::new()),
                2,
                ChannelCountMode::ClampedMax,
                ChannelInterpretation::Speakers,
                false,
                2,
                2,
            ),
            NodeSpec::ChannelSplitter { num_outputs } => (
                NodeKind::ChannelSplitter(ChannelSplitterState::new(num_outputs)?),
                num_outputs,
                ChannelCountMode::Explicit,
                ChannelInterpretation::Discrete,
                true,
                num_outputs,
                1,
            ),
            NodeSpec::ChannelMerger { num_inputs } => (
                NodeKind::ChannelMerger(ChannelMergerState::new(num_inputs)?),
                1,
                ChannelCountMode::Explicit,
                ChannelInterpretation::Speakers,
                true,
                1,
                num_inputs,
            ),
            NodeSpec::Analyser { tap_ring } => (
                NodeKind::Analyser(AnalyserNodeState::new(tap_ring)),
                2,
                ChannelCountMode::Max,
                ChannelInterpretation::Speakers,
                false,
                MAX_CHANNELS,
                MAX_CHANNELS,
            ),
            NodeSpec::MediaElementSource { ring, taint_flag } => (
                NodeKind::MediaElementSource(MediaElementSourceState::new(ring, taint_flag)),
                2,
                ChannelCountMode::Max,
                ChannelInterpretation::Speakers,
                false,
                2,
                2,
            ),
            NodeSpec::MediaStreamSource {
                ring,
                enabled,
                muted,
                ended,
            } => (
                NodeKind::MediaStreamSource(MediaStreamSourceState::new(
                    ring, enabled, muted, ended,
                )),
                2,
                ChannelCountMode::Max,
                ChannelInterpretation::Speakers,
                false,
                2,
                2,
            ),
            NodeSpec::MediaStreamDestination { ring } => (
                NodeKind::MediaStreamDestination(MediaStreamDestinationState::new(ring)),
                2,
                ChannelCountMode::Explicit,
                ChannelInterpretation::Speakers,
                false,
                2,
                2,
            ),
        };

        let n_in = kind.num_inputs();
        let n_out = kind.num_outputs();
        let n_param = kind.num_params();
        let inputs = (0..n_in)
            .map(|_| AudioBus::new(max_in_ch, ch_count.min(max_in_ch)))
            .collect();
        let outputs = (0..n_out)
            .map(|i| match &kind {
                NodeKind::Worklet(w) if w.output_channels[i] != 0 => {
                    AudioBus::new(w.output_channels[i], w.output_channels[i])
                }
                _ => AudioBus::new(max_out_ch, 1),
            })
            .collect();
        let param_mod = vec![[0.0f32; RENDER_QUANTUM_FRAMES]; n_param];
        let param_has_mod = vec![false; n_param];

        Ok(Self {
            id,
            kind,
            channel_count: ch_count,
            channel_count_mode: ch_mode,
            channel_interpretation: ch_interp,
            channel_config_fixed: fixed,
            max_channel_count: max_in_ch,
            inputs,
            outputs,
            param_mod,
            param_has_mod,
            active: false,
            tail_left: 0,
            input_active: vec![false; n_in],
        })
    }

    pub fn set_channel_config(
        &mut self,
        channel_count: Option<usize>,
        mode: Option<ChannelCountMode>,
        interp: Option<ChannelInterpretation>,
    ) -> Result<(), AudioError> {
        if self.channel_config_fixed {
            if let Some(c) = channel_count {
                if c != self.channel_count {
                    return Err(AudioError::InvalidState(
                        "channelCount is fixed on this node".into(),
                    ));
                }
            }
            if let Some(m) = mode {
                if m != self.channel_count_mode {
                    return Err(AudioError::InvalidState(
                        "channelCountMode is fixed on this node".into(),
                    ));
                }
            }
            if let Some(ip) = interp {
                if ip != self.channel_interpretation {
                    return Err(AudioError::InvalidState(
                        "channelInterpretation is fixed on this node".into(),
                    ));
                }
            }
            return Ok(());
        }
        if let Some(c) = channel_count {
            if c == 0 || c > self.max_channel_count {
                return Err(AudioError::NotSupported(format!(
                    "channelCount {c} out of range 1..={}",
                    self.max_channel_count
                )));
            }
            self.channel_count = c;
        }
        if let Some(m) = mode {
            self.channel_count_mode = m;
        }
        if let Some(ip) = interp {
            self.channel_interpretation = ip;
        }
        Ok(())
    }
}
