#![forbid(unsafe_code)]

//! Pure-Rust, headless, `#![forbid(unsafe_code)]` W3C Web Audio API 1.0/1.1 engine
//! for the MakepadOS Web Browser.
//!
//! Provides:
//! - Lock-free, allocation-free SPSC command/event/sample rings (`spsc`)
//! - Heap owners handed back from the audio thread, which frees none itself (`retire`)
//! - 128-sample planar `AudioBus`, W3C §1.6 speaker/discrete channel mixing, and `AudioBufferData` (`buffer`)
//! - Full W3C §1.5.3 `AudioParam` a-rate/k-rate automation timeline (`param`)
//! - Zero-allocation radix-2 Cooley-Tukey FFT and Blackman window (`fft`)
//! - All 19 core W3C audio nodes (`nodes_source`, `nodes_filter`, `nodes_spatial`, `nodes_fx`, `nodes_convolver`)
//! - 128-sample topological pull-eval `AudioGraph` with Tarjan SCC cycle handling (`graph`)
//! - `AudioContextController`, `RealtimeAudioRenderer` (residual FIFO + resampler), and `OfflineRenderEngine` (`engine`)
//! - Pure-Rust `decode_audio_data` pipeline for WAV, FLAC, Ogg Vorbis, Ogg Opus, WebM, MP4/M4A, MP3, and injectable AAC (`decode`)

pub mod buffer;
pub mod decode;
pub mod detmath;
pub mod engine;
pub mod fft;
pub mod graph;
pub mod graph_node;
mod graph_topology;
pub mod nodes_buffer_source;
pub mod nodes_convolver;
pub mod nodes_delay;
pub mod nodes_filter;
pub mod nodes_fx;
pub mod nodes_media;
pub mod nodes_source;
pub mod nodes_spatial;
pub mod offline;
pub mod param;
pub mod retire;
mod sched;
pub mod script_processor;
pub mod spsc;
pub mod worklet_pipeline;
pub mod worklet_thread;
pub mod worklet;

use std::fmt;

/// W3C Web Audio render quantum size in sample frames.
pub const RENDER_QUANTUM_FRAMES: usize = 128;
/// Maximum channel count supported by the engine (W3C §1.6 minimum requirement is 32).
pub const MAX_CHANNELS: usize = 32;
/// W3C `DelayNode.maxDelayTime` must be less than three minutes.
pub const MAX_DELAY_TIME_SECS: f64 = 180.0;
/// Default hardware/context sample rate in Hz.
pub const DEFAULT_SAMPLE_RATE: f32 = 48_000.0;
/// Minimum valid `BaseAudioContext` / `AudioBuffer` sample rate in Hz (W3C nominal range).
pub const MIN_SAMPLE_RATE: f32 = 3_000.0;
/// Maximum valid `BaseAudioContext` / `AudioBuffer` sample rate in Hz (W3C nominal range).
pub const MAX_SAMPLE_RATE: f32 = 768_000.0;

/// Strict opt-in policy controlling whether WebAudio (`AudioContext` / `OfflineAudioContext`)
/// is exposed to pages. Defaults to `Disabled`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WebAudioPolicy {
    /// WebAudio is disabled (strict opt-in default).
    #[default]
    Disabled,
    /// Require explicit per-origin user opt-in before enabling WebAudio.
    PromptPerOrigin,
    /// Enable WebAudio for all origins (still subject to W3C autoplay gating).
    AllowAll,
}

/// W3C autoplay user-gesture gating policy for live `AudioContext` instances.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AudioAutoplayPolicy {
    /// Require a user gesture before transitioning a new `AudioContext` to `Running`.
    #[default]
    RequireUserGesture,
    /// Allow `AudioContext` to start running immediately (for explicit opt-in / automated tests).
    Allow,
}

/// Lifecycle state of an `AudioContext` or `OfflineAudioContext` (W3C `AudioContextState`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AudioContextState {
    #[default]
    Suspended,
    Running,
    Closed,
}

impl AudioContextState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Suspended => "suspended",
            Self::Running => "running",
            Self::Closed => "closed",
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Self::Suspended => 0,
            Self::Running => 1,
            Self::Closed => 2,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Running,
            2 => Self::Closed,
            _ => Self::Suspended,
        }
    }
}

/// Hard resource and security quotas enforced across every `AudioContext` and `OfflineAudioContext`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioLimits {
    pub max_nodes_per_context: usize,
    pub max_connections_per_context: usize,
    pub max_contexts_per_origin: usize,
    pub max_decoded_buffer_bytes: usize,
    pub max_delay_time_secs: f64,
    pub max_automation_events: usize,
    pub max_convolver_frames: usize,
    pub max_waveshaper_curve_len: usize,
    pub max_periodic_wave_len: usize,
    pub max_offline_frames: usize,
    pub max_commands_per_quantum: usize,
}

impl Default for AudioLimits {
    fn default() -> Self {
        Self {
            max_nodes_per_context: 4_096,
            max_connections_per_context: 8_192,
            max_contexts_per_origin: 16,
            max_decoded_buffer_bytes: 64 * 1024 * 1024,
            max_delay_time_secs: MAX_DELAY_TIME_SECS,
            max_automation_events: 4_096,
            max_convolver_frames: 48_000 * 10,
            max_waveshaper_curve_len: 1_048_576,
            max_periodic_wave_len: 8_192,
            max_offline_frames: 48_000 * 600,
            max_commands_per_quantum: 256,
        }
    }
}

/// Structured error types mapping cleanly onto W3C DOMException / RangeError names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioError {
    NotSupported(String),
    InvalidState(String),
    IndexSize(String),
    InvalidAccess(String),
    QuotaExceeded(String),
    Range(String),
    Type(String),
    Encoding(String),
    DataClone(String),
}

impl AudioError {
    /// W3C DOMException / JS error name.
    pub fn dom_name(&self) -> &'static str {
        match self {
            Self::NotSupported(_) => "NotSupportedError",
            Self::InvalidState(_) => "InvalidStateError",
            Self::IndexSize(_) => "IndexSizeError",
            Self::InvalidAccess(_) => "InvalidAccessError",
            Self::QuotaExceeded(_) => "QuotaExceededError",
            Self::Range(_) => "RangeError",
            Self::Type(_) => "TypeError",
            Self::Encoding(_) => "EncodingError",
            Self::DataClone(_) => "DataCloneError",
        }
    }
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSupported(m)
            | Self::InvalidState(m)
            | Self::IndexSize(m)
            | Self::InvalidAccess(m)
            | Self::QuotaExceeded(m)
            | Self::Range(m)
            | Self::Type(m)
            | Self::Encoding(m)
            | Self::DataClone(m) => write!(f, "{}: {}", self.dom_name(), m),
        }
    }
}

impl std::error::Error for AudioError {}

/// Why the graph refused a change, as static text and a number: refusing one on the audio thread
/// allocates nothing. Elsewhere it converts to the [`AudioError`] script sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    NotSupported(&'static str),
    InvalidState(&'static str),
    InvalidAccess(&'static str),
    Range(&'static str),
    /// The kind of index, and the one out of range.
    IndexSize(&'static str, usize),
    /// What ran out, and its limit.
    QuotaExceeded(&'static str, usize),
}

impl From<Refusal> for AudioError {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::NotSupported(m) => Self::NotSupported(m.into()),
            Refusal::InvalidState(m) => Self::InvalidState(m.into()),
            Refusal::InvalidAccess(m) => Self::InvalidAccess(m.into()),
            Refusal::Range(m) => Self::Range(m.into()),
            Refusal::IndexSize(what, index) => Self::IndexSize(format!("{what} index {index} out of range")),
            Refusal::QuotaExceeded(what, limit) => Self::QuotaExceeded(format!("{what} ({limit}) exceeded")),
        }
    }
}

// Core re-exports for ergonomic downstream usage.
pub use buffer::{
    compute_channel_count, sanitize_quantum, sanitize_sample, sanitize_slice, AudioBufferData,
    AudioBus, ChannelCountMode, ChannelInterpretation,
};
pub use decode::{decode_audio_data, AacPacketDecoder};
pub use engine::{
    AudioContextController, ContextTelemetry, GraphCommand, GraphEvent, OfflineRenderEngine,
    OfflineStepResult, PlaybackStats, RealtimeAudioRenderer,
};
pub use fft::{apply_blackman_window, FftPlan};
pub use graph::{
    AudioGraph, EdgeTarget, GraphEdge, NodeId, NodeKind, NodeSpec, ParamIndex,
};
pub use nodes_convolver::{ConvolverIr, ConvolverNodeState};
pub use nodes_filter::{BiquadFilterState, BiquadFilterType, DelayNodeState, IirFilterState, BIQUAD_GAIN_MAX};
pub use nodes_fx::{
    AnalyserNodeState, AnalyserState, ChannelMergerState, ChannelSplitterState,
    DynamicsCompressorState, GainNodeState, OverSampleType, WaveShaperState,
};
pub use nodes_source::{
    AudioBufferSourceState, ConstantSourceState, MediaElementSourceState,
    MediaStreamDestinationState, MediaStreamSourceState, OscillatorState, OscillatorType,
    PeriodicWaveData,
};
pub use nodes_spatial::{
    AudioListenerState, DistanceModel, PannerConfig, PannerNodeState, PanningModel,
    StereoPannerState,
};
pub use param::{AudioParamState, AutomationRate, ParamEvent};
pub use retire::RetiredResource;
pub use spsc::{spsc_channel, AudioSampleRing, SpscConsumer, SpscProducer};
pub use worklet::{WorkletParameter, WorkletProcessorBridge};
