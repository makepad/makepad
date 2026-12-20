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
use crate::{AudioError, AudioLimits, Refusal, MAX_CHANNELS, RENDER_QUANTUM_FRAMES};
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
    /// One of the nine `AudioListener` params (positionX .. upZ).
    Listener { param: ParamIndex },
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

// The same ordered fields define both a node's parameter count and its ParamIndex mapping.
macro_rules! node_parameters {
    ($($kind:ident => [$($field:ident),+]),+ $(,)?) => {
        pub fn num_params(&self) -> usize {
            match self {
                Self::Worklet(w) => w.num_params(),
                $(Self::$kind(node) => [$(&node.$field),+].len(),)+
                _ => 0,
            }
        }

        pub fn param_mut(&mut self, index: ParamIndex) -> Option<&mut AudioParamState> {
            let i = index.0 as usize;
            match self {
                Self::Worklet(w) => w.param_mut(i),
                $(Self::$kind(node) => [$(&mut node.$field),+].into_iter().nth(i),)+
                _ => None,
            }
        }
    };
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

    node_parameters! {
        Gain => [gain],
        Oscillator => [frequency, detune],
        AudioBufferSource => [playback_rate, detune],
        ConstantSource => [offset],
        BiquadFilter => [frequency, detune, q, gain],
        Delay => [delay_time],
        StereoPanner => [pan],
        Panner => [position_x, position_y, position_z, orientation_x, orientation_y, orientation_z],
        DynamicsCompressor => [threshold, knee, ratio, attack, release],
    }

    pub fn is_delay(&self) -> bool {
        matches!(self, Self::Delay(_))
    }

    /// The node's tail once its inputs stop actively processing.
    pub fn tail(&self, sample_rate: f32, quantum: usize) -> Tail {
        match self {
            Self::Delay(d) => Tail::Frames(
                (d.max_delay_time() * sample_rate as f64).ceil() as u64 + quantum as u64,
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
        let max_channels = channels.clamp(1, MAX_CHANNELS);
        Self::from_kind(NodeId::DESTINATION, NodeKind::Destination { max_channels }, RENDER_QUANTUM_FRAMES)
    }

    /// Construct a node from a [`NodeSpec`] on the caller/JS thread (zero audio-thread alloc).
    pub fn from_spec(
        id: NodeId,
        spec: NodeSpec,
        sample_rate: f32,
        limits: &AudioLimits,
        quantum: usize,
    ) -> Result<Self, AudioError> {
        let max_ev = limits.max_automation_events;
        let kind = match spec {
            NodeSpec::Worklet { number_of_inputs, output_channels, parameters, processor } => {
                NodeKind::Worklet(WorkletNodeState::new(
                    number_of_inputs, output_channels, parameters, processor, max_ev, quantum,
                )?)
            }
            NodeSpec::Gain => NodeKind::Gain(GainNodeState::new(max_ev)),
            NodeSpec::Oscillator => NodeKind::Oscillator(OscillatorState::new(sample_rate, max_ev)),
            NodeSpec::AudioBufferSource => NodeKind::AudioBufferSource(AudioBufferSourceState::new(max_ev)),
            NodeSpec::ConstantSource => NodeKind::ConstantSource(ConstantSourceState::new(max_ev)),
            NodeSpec::BiquadFilter => NodeKind::BiquadFilter(BiquadFilterState::new(sample_rate, max_ev)),
            NodeSpec::IirFilter { feedforward, feedback } => {
                NodeKind::IirFilter(IirFilterState::new(&feedforward, &feedback, sample_rate)?)
            }
            NodeSpec::Delay { max_delay_time } => NodeKind::Delay(DelayNodeState::new(
                max_delay_time, limits.max_delay_time_secs, sample_rate, max_ev,
            )?),
            NodeSpec::StereoPanner => NodeKind::StereoPanner(StereoPannerState::new(max_ev)),
            NodeSpec::Panner => NodeKind::Panner(PannerNodeState::new(max_ev)),
            NodeSpec::DynamicsCompressor => {
                NodeKind::DynamicsCompressor(DynamicsCompressorState::new(sample_rate, max_ev))
            }
            NodeSpec::WaveShaper => NodeKind::WaveShaper(WaveShaperState::new()),
            NodeSpec::Convolver => NodeKind::Convolver(ConvolverNodeState::new()),
            NodeSpec::ChannelSplitter { num_outputs } => {
                NodeKind::ChannelSplitter(ChannelSplitterState::new(num_outputs)?)
            }
            NodeSpec::ChannelMerger { num_inputs } => {
                NodeKind::ChannelMerger(ChannelMergerState::new(num_inputs)?)
            }
            NodeSpec::Analyser { tap_ring } => NodeKind::Analyser(AnalyserNodeState::new(tap_ring)),
            NodeSpec::MediaElementSource { ring, taint_flag } => {
                NodeKind::MediaElementSource(MediaElementSourceState::new(ring, taint_flag))
            }
            NodeSpec::MediaStreamSource { ring, enabled, muted, ended } => {
                NodeKind::MediaStreamSource(MediaStreamSourceState::new(ring, enabled, muted, ended))
            }
            NodeSpec::MediaStreamDestination { ring } => {
                NodeKind::MediaStreamDestination(MediaStreamDestinationState::new(ring))
            }
        };
        Ok(Self::from_kind(id, kind, quantum))
    }

    fn from_kind(id: NodeId, mut kind: NodeKind, quantum: usize) -> Self {
        use ChannelCountMode::{ClampedMax, Explicit, Max};

        // The channelCount attribute is independent of the allocated bus limits.
        // In particular a mono source still starts with the default channelCount of 2.
        let (channel_count, channel_count_mode, max_input, max_output) = match &kind {
            NodeKind::Destination { max_channels } => (*max_channels, Explicit, *max_channels, 0),
            NodeKind::Oscillator(_) | NodeKind::ConstantSource(_) => (2, Max, 1, 1),
            NodeKind::AudioBufferSource(_) => (2, Max, 1, MAX_CHANNELS),
            NodeKind::StereoPanner(_) | NodeKind::Panner(_)
            | NodeKind::DynamicsCompressor(_) | NodeKind::Convolver(_) => (2, ClampedMax, 2, 2),
            NodeKind::ChannelSplitter(s) => (s.num_outputs, Explicit, s.num_outputs, 1),
            NodeKind::ChannelMerger(m) => (1, Explicit, 1, m.num_inputs),
            NodeKind::MediaElementSource(_) | NodeKind::MediaStreamSource(_) => (2, Max, 2, 2),
            NodeKind::MediaStreamDestination(_) => (2, Explicit, 2, 2),
            NodeKind::Worklet(_) | NodeKind::Gain(_) | NodeKind::BiquadFilter(_)
            | NodeKind::IirFilter(_) | NodeKind::Delay(_) | NodeKind::WaveShaper(_)
            | NodeKind::Analyser(_) => (2, Max, MAX_CHANNELS, MAX_CHANNELS),
        };
        let channel_config_fixed = matches!(kind, NodeKind::ChannelSplitter(_) | NodeKind::ChannelMerger(_));
        let channel_interpretation = if matches!(kind, NodeKind::ChannelSplitter(_)) {
            ChannelInterpretation::Discrete
        } else {
            ChannelInterpretation::Speakers
        };
        let n_in = kind.num_inputs();
        let n_out = kind.num_outputs();
        let n_param = kind.num_params();
        let inputs = (0..n_in)
            .map(|_| AudioBus::new(max_input, channel_count.min(max_input)))
            .collect();
        let outputs = (0..n_out)
            .map(|i| match &kind {
                NodeKind::Worklet(w) if w.output_channels[i] != 0 => {
                    AudioBus::new(w.output_channels[i], w.output_channels[i])
                }
                _ => AudioBus::new(max_output, 1),
            })
            .collect();
        let param_mod = vec![[0.0f32; RENDER_QUANTUM_FRAMES]; n_param];
        let param_has_mod = vec![false; n_param];
        if let NodeKind::Delay(delay) = &mut kind {
            delay.set_quantum(quantum);
        }
        for index in 0..n_param {
            if let Some(param) = kind.param_mut(ParamIndex(index as u8)) {
                param.set_quantum(quantum);
            }
        }

        Self {
            id,
            kind,
            channel_count,
            channel_count_mode,
            channel_interpretation,
            channel_config_fixed,
            max_channel_count: max_input,
            inputs,
            outputs,
            param_mod,
            param_has_mod,
            active: false,
            tail_left: 0,
            input_active: vec![false; n_in],
        }
    }

    pub fn set_channel_config(
        &mut self,
        channel_count: Option<usize>,
        mode: Option<ChannelCountMode>,
        interp: Option<ChannelInterpretation>,
    ) -> Result<(), Refusal> {
        if self.channel_config_fixed {
            if channel_count.is_some_and(|count| count != self.channel_count) {
                return Err(Refusal::InvalidState("channelCount is fixed on this node"));
            }
            if mode.is_some_and(|mode| mode != self.channel_count_mode) {
                return Err(Refusal::InvalidState("channelCountMode is fixed on this node"));
            }
            if interp.is_some_and(|interp| interp != self.channel_interpretation) {
                return Err(Refusal::InvalidState("channelInterpretation is fixed on this node"));
            }
            return Ok(());
        }
        if let Some(c) = channel_count {
            if c == 0 || c > self.max_channel_count {
                return Err(Refusal::NotSupported("channelCount out of range"));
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
