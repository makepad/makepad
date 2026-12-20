#![forbid(unsafe_code)]
//! Data and host service contracts for local inference, speech and media taps.
//! Calls that perform inference run on host workers outside realtime callbacks.

use crate::media::VideoFrameSurface;
use std::sync::Arc;

/// Capabilities of the selected host backend after applying device and quota limits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebNnCapabilities {
    pub available: bool,
    pub backend_name: String,        // e.g. "CoreML ANE", "Metal", "Vulkan", "CUDA", "CpuMatrix (SME2)", "Reference"
    pub device_type: WebNnDeviceType, // Cpu | Gpu | Npu
    pub supported_dtypes: Vec<WebNnDtype>,
    pub supported_ops: Vec<WebNnOpKind>,
    pub max_tensor_bytes: u64,
    pub max_context_vram_bytes: u64,
}

/// Storage type of each tensor element.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WebNnDtype { Float32, Float16, Int32, Uint32, Int8, Uint8 }

/// Requested or selected execution device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WebNnDeviceType { Cpu, Gpu, Npu }

/// Shape in outermost-to-innermost order. The empty shape describes a scalar.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WebNnTensorDesc {
    pub dtype: WebNnDtype,
    pub shape: Vec<u32>,
    pub readable: bool,
    pub writable: bool,
}

impl WebNnTensorDesc {
    /// Packed storage size before device alignment. Reject invalid or overflowing shapes.
    pub fn byte_len(&self) -> Result<u64, WebNnError> {
        let bytes = match self.dtype {
            WebNnDtype::Float32 | WebNnDtype::Int32 | WebNnDtype::Uint32 => 4u64,
            WebNnDtype::Float16 => 2,
            WebNnDtype::Int8 | WebNnDtype::Uint8 => 1,
        };
        self.shape.iter().try_fold(bytes, |size, &dim| {
            if dim == 0 { return Err(WebNnError::InvalidDescriptor); }
            size.checked_mul(u64::from(dim)).ok_or(WebNnError::QuotaExceeded)
        })
    }
}

/// Operation names used by support queries and the graph compiler.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WebNnOpKind {
    Conv1d, Conv2d, MatMul, Gemm, BiasAdd, Add, Sub, Mul, Div, Pow,
    Relu, Gelu, Silu, Sigmoid, Tanh, LayerNormalization, BatchNormalization,
    Softmax, ScaledDotProductAttention, Reshape, Transpose, Slice, Concat, Cast,
    AveragePool2d, MaxPool2d, Resample2d, Gather, ReduceMean, ReduceSum, ReduceMax,
    ReduceMin, Exp, Log, Sqrt, Abs, Neg, Clamp, Where, QuantizeLinear, DequantizeLinear,
}

/// Operation parameters after resolving builder defaults. Spatial operations
/// use channels first and output-input-spatial filters. Padding is a pair
/// (before, after) per spatial dimension. Output shapes and casts use the node descriptor.
#[derive(Clone, Debug, PartialEq)]
pub enum WebNnOpOptions {
    None,
    Conv { padding: Vec<[u32; 2]>, strides: Vec<u32>, dilations: Vec<u32>, groups: u32 },
    Gemm { alpha: f32, beta: f32, transpose_a: bool, transpose_b: bool },
    Normalization { axes: Vec<u32>, epsilon: f32 },
    Attention { scale: f32, causal: bool },
    Axis(u32),
    Transpose { permutation: Vec<u32> },
    Slice { starts: Vec<u32>, sizes: Vec<u32>, strides: Vec<u32> },
    Pool { window: [u32; 2], padding: [[u32; 2]; 2], strides: [u32; 2], dilations: [u32; 2] },
    Resample { axes: [u32; 2], linear: bool },
    Reduce { axes: Vec<u32>, keep_dimensions: bool },
    Clamp { min: f32, max: f32 },
}

/// Each node produces one tensor. Input indices must refer to earlier nodes.
#[derive(Clone, Debug, PartialEq)]
pub enum WebNnOperand {
    Input(String),
    Constant(Arc<[u8]>),
    Op { kind: WebNnOpKind, inputs: Vec<u32>, options: WebNnOpOptions },
}

/// One graph operand and its expected result type, checked again by the host.
#[derive(Clone, Debug, PartialEq)]
pub struct WebNnNode {
    pub desc: WebNnTensorDesc,
    pub operand: WebNnOperand,
}

/// Topologically ordered graph with named outputs referring to node indices.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WebNnGraphIr {
    pub nodes: Vec<WebNnNode>,
    pub outputs: Vec<(String, u32)>,
}

/// Failures reported by WebNN context, tensor and graph operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebNnError {
    NotSupported, PermissionDenied, InvalidDescriptor, InvalidGraph, InvalidHandle,
    QuotaExceeded, ContextLost, Aborted, ExecutionFailed(String),
}

/// Shared builder and host shape rules. Only reshape and resample accept a
/// caller-supplied shape. The host compares the result with the submitted IR.
pub fn infer_desc(kind: WebNnOpKind, inputs: &[&WebNnTensorDesc], options: &WebNnOpOptions,
    shape: Option<Vec<u32>>, cast: Option<WebNnDtype>) -> Result<WebNnTensorDesc, WebNnError> {
    use WebNnDtype::*;
    use WebNnError::{InvalidGraph, NotSupported};
    use WebNnOpKind::*;
    use WebNnOpOptions as Opt;

    fn broadcast(left: &[u32], right: &[u32]) -> Result<Vec<u32>, WebNnError> {
        let mut shape = vec![1; left.len().max(right.len())];
        for dims in [left, right] {
            for (dim, &n) in shape.iter_mut().rev().zip(dims.iter().rev()) {
                if *dim != n && *dim != 1 && n != 1 { return Err(InvalidGraph) }
                *dim = n.max(*dim);
            }
        }
        Ok(shape)
    }

    fn spatial(input: u32, kernel: u32, padding: [u32; 2], stride: u32, dilation: u32)
        -> Result<u32, WebNnError> {
        if kernel == 0 || dilation == 0 || stride == 0 { return Err(InvalidGraph) }
        let window = u64::from(kernel - 1) * u64::from(dilation) + 1;
        let padded = u64::from(input) + u64::from(padding[0]) + u64::from(padding[1]);
        let len = padded.checked_sub(window).ok_or(InvalidGraph)? / u64::from(stride) + 1;
        u32::try_from(len).map_err(|_| InvalidGraph)
    }

    let first = *inputs.first().ok_or(InvalidGraph)?;
    for desc in inputs {
        desc.byte_len()?;
        if desc.dtype == Float16 { return Err(NotSupported) }
    }
    let x = &first.shape;
    let rank = x.len();
    let mut dtype = first.dtype;
    let mut out = x.clone();
    let arity = inputs.len();
    let check = |valid| if valid { Ok(()) } else { Err(InvalidGraph) };
    let axes_mask = |axes: &[u32]| {
        let mut seen = vec![false; rank];
        for &axis in axes {
            let bit = seen.get_mut(axis as usize).ok_or(InvalidGraph)?;
            check(!*bit)?;
            *bit = true;
        }
        Ok::<_, WebNnError>(seen)
    };
    if !matches!(kind, Cast | Where | Gather | QuantizeLinear | DequantizeLinear | Reshape)
        && inputs.iter().any(|d| d.dtype != Float32) {
        return Err(NotSupported);
    }
    match (kind, options) {
        (Conv1d | Conv2d, Opt::Conv { padding, strides, dilations, groups }) => {
            let n = if kind == Conv2d { 2 } else { 1 };
            check((2..=3).contains(&arity) && rank == n + 2 && padding.len() == n &&
                strides.len() == n && dilations.len() == n && *groups != 0)?;
            let w = &inputs[1].shape;
            check(w.len() == rank && w[1].checked_mul(*groups) == Some(x[1]) &&
                w[0] % groups == 0 && (arity == 2 || inputs[2].shape == [w[0]]))?;
            out[1] = w[0];
            for i in 0..n {
                out[i + 2] = spatial(x[i + 2], w[i + 2], padding[i], strides[i], dilations[i])?;
            }
        }
        (MatMul, Opt::None) => {
            check(arity == 2 && rank >= 2)?;
            let [k, n] = inputs[1].shape[..] else { return Err(NotSupported) };
            check(x[rank - 1] == k)?;
            out[rank - 1] = n;
        }
        (Gemm, Opt::Gemm { alpha, beta, transpose_a, transpose_b }) => {
            check((2..=3).contains(&arity) && alpha.is_finite() && beta.is_finite())?;
            let b = &inputs[1].shape;
            check(rank == 2 && b.len() == 2)?;
            let (i, j) = (*transpose_a as usize, *transpose_b as usize);
            check(x[1 - i] == b[j])?;
            out = vec![x[i], b[1 - j]];
            if arity == 3 { check(broadcast(&out, &inputs[2].shape)? == out)? }
        }
        (BiasAdd, Opt::None) => check(arity == 2 && rank > 0 && inputs[1].shape == [x[rank - 1]])?,
        (Add | Sub | Mul | Div | Pow, Opt::None) => {
            check(arity == 2)?;
            out = broadcast(x, &inputs[1].shape)?;
        }
        (Relu | Gelu | Silu | Sigmoid | Tanh | Exp | Log | Sqrt | Abs | Neg, Opt::None) => check(arity == 1)?,
        (LayerNormalization | BatchNormalization, Opt::Normalization { axes, epsilon }) => {
            check(!axes.is_empty() && epsilon.is_finite() && *epsilon > 0.0)?;
            axes_mask(axes)?;
            if kind == BatchNormalization {
                check(axes.len() == 1 && (3..=5).contains(&arity))?;
            } else {
                check(arity <= 3)?;
            }
            let dims: Vec<_> = axes.iter().map(|&i| x[i as usize]).collect();
            check(inputs[1..].iter().all(|d| d.shape == dims))?;
        }
        (Softmax, Opt::Axis(axis)) => check(arity == 1 && (*axis as usize) < rank)?,
        (ScaledDotProductAttention, Opt::Attention { scale, .. }) => {
            check(arity == 3 && rank == 3 && inputs[1].shape.len() == 3 &&
                inputs[1].shape == inputs[2].shape && inputs[1].shape[0] == x[0] &&
                inputs[1].shape[2] == x[2] && scale.is_finite())?;
        }
        (Reshape, Opt::None) => {
            check(arity == 1)?;
            out = shape.ok_or(InvalidGraph)?;
        }
        (Transpose, Opt::Transpose { permutation }) => {
            check(arity == 1 && permutation.len() == rank)?;
            axes_mask(permutation)?;
            out = permutation.iter().map(|&a| x[a as usize]).collect();
        }
        (Slice, Opt::Slice { starts, sizes, strides }) => {
            check(arity == 1 && starts.len() == rank && sizes.len() == rank && strides.len() == rank)?;
            for i in 0..rank {
                check(strides[i] > 0 && sizes[i] > 0 &&
                    starts[i].checked_add(sizes[i]).is_some_and(|end| end <= x[i]))?;
                out[i] = sizes[i].div_ceil(strides[i]);
            }
        }
        (Concat, Opt::Axis(axis)) => {
            let i = *axis as usize;
            check(i < rank)?;
            for d in &inputs[1..] {
                check(d.shape.len() == rank && d.shape[..i] == x[..i] && d.shape[i + 1..] == x[i + 1..])?;
                out[i] = out[i].checked_add(d.shape[i]).ok_or(InvalidGraph)?;
            }
        }
        (Cast, Opt::None) => {
            check(arity == 1)?;
            dtype = cast.ok_or(InvalidGraph)?;
            if dtype == Float16 { return Err(NotSupported) }
        }
        (AveragePool2d | MaxPool2d, Opt::Pool { window, padding, strides, dilations }) => {
            check(arity == 1 && rank == 4)?;
            for i in 0..2 {
                out[i + 2] = spatial(x[i + 2], window[i], padding[i], strides[i], dilations[i])?;
            }
        }
        (Resample2d, Opt::Resample { axes, .. }) => {
            check(arity == 1 && rank == 4)?;
            let mask = axes_mask(axes)?;
            out = shape.ok_or(InvalidGraph)?;
            check(out.len() == rank && (0..rank).all(|i| mask[i] || out[i] == x[i]))?;
        }
        (Gather, Opt::Axis(axis)) => {
            let i = *axis as usize;
            check(arity == 2 && i < rank && dtype == Float32 && matches!(inputs[1].dtype, Int32 | Uint32))?;
            out.splice(i..=i, inputs[1].shape.iter().copied());
        }
        (ReduceMean | ReduceSum | ReduceMax | ReduceMin, Opt::Reduce { axes, keep_dimensions }) => {
            check(arity == 1)?;
            let mask = axes_mask(axes)?;
            out = x.iter().enumerate().filter_map(|(i, &v)| {
                if mask[i] { keep_dimensions.then_some(1) } else { Some(v) }
            }).collect();
        }
        (Clamp, Opt::Clamp { min, max }) => check(arity == 1 && min <= max)?,
        (Where, Opt::None) => {
            check(arity == 3 && dtype == Uint8 && inputs[1].dtype == Float32 && inputs[2].dtype == Float32)?;
            dtype = Float32;
            out = broadcast(&broadcast(x, &inputs[1].shape)?, &inputs[2].shape)?;
        }
        (QuantizeLinear | DequantizeLinear, Opt::None) => {
            check(arity == 3 && inputs[1].dtype == Float32 && matches!(inputs[2].dtype, Int8 | Uint8) &&
                inputs[1].shape == inputs[2].shape && broadcast(x, &inputs[1].shape)? == *x)?;
            if kind == QuantizeLinear {
                check(dtype == Float32)?;
                dtype = inputs[2].dtype;
            } else {
                check(dtype == inputs[2].dtype)?;
                dtype = Float32;
            }
        }
        _ => return Err(InvalidGraph),
    }
    let desc = WebNnTensorDesc { dtype, shape: out, readable: false, writable: false };
    let bytes = desc.byte_len()?;
    if kind == Reshape { check(bytes == first.byte_len()?)? }
    Ok(desc)
}

/// Telemetry returned per dispatch to prove zero-copy vs CPU transfer honestly.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WebNnDispatchStats {
    pub backend_tier: u8,         // 0=CompiledGraph(ANE/Metal/Vulkan/CUDA), 1=Compute/CpuMatrix, 2=Reference
    pub host_copied_bytes: u64,
    pub device_alloc_bytes: u64,
    pub zero_copy_tensors: u32,
}

/// Host-owned contexts isolate tensor and graph IDs. Destroying a context
/// cancels dispatches and releases all of its outstanding allocations.
pub trait WebNnBackend: Send + Sync {
    fn capabilities(&self, device_pref: WebNnDeviceType) -> WebNnCapabilities;
    fn create_context(&self, origin: &str, device_pref: WebNnDeviceType, vram_quota_bytes: u64)
        -> Result<u64, WebNnError>;
    fn destroy_context(&self, ctx_id: u64);
    fn create_tensor(&self, ctx_id: u64, desc: &WebNnTensorDesc) -> Result<u64, WebNnError>;
    fn write_tensor(&self, ctx_id: u64, tensor_id: u64, bytes: &[u8]) -> Result<(), WebNnError>;
    fn read_tensor(&self, ctx_id: u64, tensor_id: u64) -> Result<Vec<u8>, WebNnError>;
    fn destroy_tensor(&self, ctx_id: u64, tensor_id: u64);
    fn compile_graph(&self, ctx_id: u64, graph: &WebNnGraphIr) -> Result<u64, WebNnError>;
    fn dispatch(&self, ctx_id: u64, graph_id: u64, inputs: &[(String, u64)], outputs: &[(String, u64)])
        -> Result<WebNnDispatchStats, WebNnError>;
    fn destroy_graph(&self, ctx_id: u64, graph_id: u64);
}

/// The service requested by a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WindowAiTaskKind { Prompt, Summarizer, Translator, LanguageDetector }

/// Model availability for a particular origin and task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowAiAvailability { Unavailable, Downloadable, Downloading, Available }

/// Host-approved identity, task options and per-session budgets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowAiSessionSpec {
    pub context_id: u64,
    pub origin: String,
    pub kind: WindowAiTaskKind,
    pub system_prompt: Option<String>,
    pub source_language: Option<String>,
    pub target_language: Option<String>,
    pub max_input_tokens: u32,
    pub max_output_tokens: u32,
    pub timeout_ms: u64,
}

/// Tokens consumed by a prompt and its generated response.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowAiUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
}

/// Failures during model selection, session creation or streaming.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowAiError {
    Unavailable, PermissionDenied, InvalidSession, InvalidInput, QuotaExceeded,
    Timeout, Aborted, ExecutionFailed(String),
}

/// Origin-scoped inference without access to personal sessions or tools.
/// A false return from the chunk consumer requests immediate cancellation.
pub trait WindowAiBackend: Send + Sync + std::any::Any {
    fn availability(&self, kind: WindowAiTaskKind, origin: &str) -> WindowAiAvailability;
    fn create_session(&self, spec: WindowAiSessionSpec) -> Result<u64, WindowAiError>;
    fn prompt_stream(&self, session_id: u64, input: &str, on_chunk: &mut dyn FnMut(&str) -> bool)
        -> Result<WindowAiUsage, WindowAiError>;
    fn cancel_session(&self, session_id: u64);
    fn destroy_session(&self, session_id: u64);
}

/// Settings for one recognition session with a mono 16 kHz PCM input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpeechRecogConfig {
    pub language: String,
    pub continuous: bool,
    pub interim_results: bool,
    pub max_alternatives: u32,
}

/// One interim or final recognition hypothesis on the input timeline.
#[derive(Clone, Debug, PartialEq)]
pub struct SpeechTranscriptEvent {
    pub text: String,
    pub confidence: f32,
    pub is_final: bool,
    pub start_ms: u64,
    pub end_ms: u64,
}

/// Public voice identity and language for speech synthesis.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpeechVoiceInfo {
    pub voice_uri: String,
    pub name: String,
    pub language: String,
    pub local_service: bool,
    pub is_default: bool,
}

/// One utterance. The backend returns mono PCM at the requested sample rate.
#[derive(Clone, Debug, PartialEq)]
pub struct SpeechSynthRequest {
    pub text: String,
    pub language: String,
    pub voice_uri: Option<String>,
    pub rate: f32,
    pub pitch: f32,
    pub volume: f32,
    pub sample_rate_hz: u32,
}

/// Speech input, session or synthesis failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpeechError {
    Unavailable, PermissionDenied, InvalidSession, InvalidInput, UnsupportedLanguage,
    VoiceUnavailable, NoSpeech, Aborted, ExecutionFailed(String),
}

/// Host recognition and synthesis for Web Speech and live captions.
pub trait SpeechBackend: Send + Sync + std::any::Any {
    fn stt_available(&self) -> bool;
    fn start_recognition(&self, cfg: SpeechRecogConfig) -> Result<u64, SpeechError>;
    fn push_pcm_16k(&self, session_id: u64, samples: &[f32]) -> Result<Vec<SpeechTranscriptEvent>, SpeechError>;
    fn cancel_recognition(&self, id: u64) { let _ = self.stop_recognition(id); }
    fn stop_recognition(&self, session_id: u64) -> Result<Vec<SpeechTranscriptEvent>, SpeechError>;
    fn list_voices(&self) -> Vec<SpeechVoiceInfo>;
    fn synthesize(&self, req: SpeechSynthRequest) -> Result<Vec<f32>, SpeechError>;
}

/// Host provenance for one media source generation. Recheck the live grant,
/// document and monotonic deadline both before processing and before delivery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TapLeaseStamp {
    pub capability_id: u64,
    pub context_id: u64,
    pub tab_id: u64,
    pub frame_id: u64,
    pub doc_incarnation: u64,
    pub origin: String,
    pub source_gen: u64,
    pub grant_expiry_ms: u64,
}

/// A decoded frame retains its original surface lease for the duration of a tap.
#[derive(Clone, Debug)]
pub struct VideoTapPacket {
    pub frame: VideoFrameSurface,
    pub stamp: TapLeaseStamp,
}

/// Both formats fill 512 samples. Stereo frames are interleaved left first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioTapFormat { Mono16Khz, Stereo48Khz }

/// Reusable PCM block timestamped at the first sample. The consumer must
/// retain the shared stamp until the realtime producer has retired the tap.
#[derive(Clone, Debug)]
pub struct AudioTapChunk {
    pub stamp: Arc<TapLeaseStamp>,
    pub pts_ns: i64,
    pub format: AudioTapFormat,
    pub samples: [f32; 512],
}

/// Authorized caption interval relative to the source timeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveCaptionCue {
    pub tab_id: u64,
    pub origin: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    pub is_final: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tensor_size_checks_dimensions_before_allocation() {
        let tensor = |shape| WebNnTensorDesc { dtype: WebNnDtype::Float16, shape, readable: true, writable: false };
        assert_eq!(tensor(vec![]).byte_len(), Ok(2));
        assert_eq!(tensor(vec![2, 3, 5]).byte_len(), Ok(60));
        assert_eq!(tensor(vec![0]).byte_len(), Err(WebNnError::InvalidDescriptor));
        assert_eq!(tensor(vec![u32::MAX; 2]).byte_len(), Err(WebNnError::QuotaExceeded));
    }
}

/// Only trusted media-host producers may construct tap results. The producer
/// retains the source generation and checks protection, expiry and cancellation
/// at consumption, even if a subscriber buffered the result.
pub trait PreparedVideo {
    type Payload;
    fn stamp(&self) -> &TapLeaseStamp;
    fn gpu_zero_copy(&self) -> bool;
    fn into_live(self) -> Option<Self::Payload>;
}

/// Asynchronous subscribers must consume through the grant-bearing wrapper.
pub trait AuthorizedCaption {
    fn stamp(&self) -> &TapLeaseStamp;
    fn into_cue(self) -> Option<LiveCaptionCue>;
}
