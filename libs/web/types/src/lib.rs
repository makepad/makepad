#![forbid(unsafe_code)]

pub mod a11y;
pub mod clipboard;
pub mod coverage;
pub mod display_list;
pub mod geom;
pub mod gpu;
pub mod gpu_policy;
pub mod gpu_types;
pub mod input;
pub mod media;
pub mod rtc;
pub mod text;

pub use a11y::*;
pub use clipboard::{ClipboardHost, ClipboardPayload, ClipboardReadPolicy, MemoryClipboardHost, MAX_CLIPBOARD_BYTES};
pub use coverage::{ellipse_mask, polygon_mask, CoverageMask};
pub use display_list::{
    BlendMode, CanvasHandle, ClipShape, DecorationStyle, DisplayItem, DisplayList, FilterOp, FormControlKind, GradientFill,
    GradientKind, GradientStop, ImageHandle, PictureRef, ScrollId, SvgHandle, TextDecoration, MASK_LUMINANCE, MAX_FILTER_REACH_PX,
};
pub use geom::{BorderRadii, BorderStyle, Color, EdgeSizes, Point, Rect, Size};
pub use gpu::{GpuBackend, GpuDevice, GpuError, MockGpuBackend, MockGpuDevice, MockGpuRecord};
pub use gpu_policy::{
    GpuLimits, GpuServiceStats, OriginGpuStats, SanitizedAdapterInfo, Web3dApi, Web3dOriginDecision, Web3dPermissionStore,
    WebGpuPolicy,
};
pub use gpu_types::{
    CanvasSurfaceDesc, GpuAddressMode, GpuBindGroupLayoutEntry, GpuBindingType, GpuBlendComponent, GpuBlendFactor,
    GpuBlendOperation, GpuBlendState, GpuBufferDesc, GpuBufferId, GpuBufferUsage, GpuCanvasBacking, GpuCanvasSurface,
    GpuColorAttachment, GpuColorTargetState, GpuColorWrite, GpuCommand, GpuCompareFunction, GpuCompilationMessage,
    GpuCompilationMessageKind, GpuComputePassCmd, GpuComputePipelineDesc, GpuComputePipelineId, GpuCullMode,
    GpuDepthStencilAttachment, GpuDepthStencilState, GpuDeviceEvent, GpuDeviceId, GpuFilterMode, GpuFrontFace,
    GpuIndexFormat, GpuLoadOp, GpuPrimitiveTopology, GpuRenderPassCmd, GpuRenderPipelineDesc, GpuRenderPipelineId,
    GpuRenderTarget, GpuResourceBinding, GpuSamplerDesc, GpuShaderId, GpuShaderStage, GpuShaderVarType,
    GpuStencilFaceState, GpuStencilOperation, GpuStoreOp, GpuSurfaceId, GpuSurfaceLease, GpuSurfaceRelease,
    GpuTexDataLayout, GpuTextureAspect, GpuTextureCopyEndpoint, GpuTextureCopyOp, GpuTextureDesc, GpuTextureDimension,
    GpuTextureFormat, GpuTextureId, GpuTextureSampleType, GpuTextureUsage, GpuTextureViewDimension, GpuTextureWriteDst,
    GpuVertexAttribute, GpuVertexBufferLayout, GpuVertexFormat, GpuVertexStepMode, OriginGpuId, ReadbackTarget,
    WebGlActiveAttrib, WebGlActiveUniform, WebGlActiveUniformBlock, WebGlProgramCompileReq, WebGlProgramReflection,
    WebGlShaderVersion, WgslEntryPointInfo, WgslModuleReflection, WgslOverrideInfo,
};
pub use input::{CursorKind, PageCommand, PageEvent, WebInputEvent};
pub use media::{
    AudioAutoplayPolicy, AudioOutputHandle, AudioOutputSlot, AudioRenderSource, MediaAudioTap, VideoHandle,
    WebAudioPermissionStore, WebAudioPolicy,
};
pub use rtc::{
    ActiveCaptureState, AudioCaptureHandle, AudioCaptureParams, CapturedAudioChunk,
    CapturedVideoFrame, IcePrivacyPolicy, LiveAudioOutputSink, MediaAccessRequest,
    MediaDeviceCapabilities, MediaDeviceHost, MediaDeviceKind, MediaDevicePolicy, PermissionScope,
    RawMediaDeviceInfo, RtcPolicyConfig, VideoCaptureHandle, VideoCaptureParams, WebRtcPolicy,
};
pub use text::{spacing_clusters, FixedTextMeasurer, FontMetrics, FontSpec, TextMeasurer};
