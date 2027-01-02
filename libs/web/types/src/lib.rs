#![forbid(unsafe_code)]

pub mod a11y;
pub mod ai;
pub mod charset;
pub mod clipboard;
pub mod coverage;
pub mod display_list;
pub mod domain_ipc;
mod fast_hash;
mod handle_slab;
mod ipc_items;
pub mod g711;
pub mod geom;
pub mod gpu;
pub mod gpu_policy;
pub mod gpu_surface;
pub mod gpu_types;
pub mod input;
pub mod media;
pub mod media_store;
pub mod rtc;
pub mod scene;
mod scrollbars;
pub mod text;
pub mod webmcp;

pub use a11y::*;
pub use clipboard::{ClipboardHost, ClipboardPayload, ClipboardReadPolicy, MemoryClipboardHost, MAX_CLIPBOARD_BYTES};
pub use coverage::{ellipse_mask, polygon_mask, CoverageMask};
pub use display_list::{
    BackdropFilterData, BlendMode, BorderData, BoxShadowData, CanvasHandle, ClipShape, DecorationStyle, DisplayItem, DisplayList, EmbeddedSurfacePlacement,
    FillGradientData, FillImageData, FilterOp, FontTableId, FormControlData, FormControlKind, GradientFill, GradientKind,
    GradientStop, ImageHandle, PictureRef, Plane3DData, PushFilterData, ScrollId, SurfaceId, SvgClipPathData, SvgFilterData, SvgHandle,
    SvgMaskData, TextDecoration, TextRunRef, TextSpan, Transform3DData, MASK_LUMINANCE, MAX_FILTER_REACH_PX,
};
pub use fast_hash::{FastHasher, FastMap, FastSet};
pub use handle_slab::HandleSlab;
pub use geom::{radius_overlap_factor, BorderRadii, BorderStyle, Color, EdgeSizes, Point, Rect, Size};
pub use gpu::{
    GpuBackend, GpuCanvas2dClip, GpuCanvas2dDraw, GpuCanvas2dOp, GpuCanvas2dShadow, GpuCanvas2dSource, GpuCompositeOp, GpuDevice,
    GpuError, GpuUnpack, GpuUnpackColor, GpuUploadChannels, MockGpuBackend, MockGpuDevice, MockGpuRecord, VideoTextureUploadDesc,
};
pub use gpu_policy::{
    GpuLimits, GpuServiceStats, OriginGpuStats, SanitizedAdapterInfo, Web3dApi, Web3dOriginDecision, Web3dPermissionStore,
    WebGpuPolicy,
};
pub use gpu_surface::*;
pub use gpu_types::{
    CanvasSurfaceDesc, GpuAddressMode, GpuBindGroupLayoutEntry, GpuBindingType, GpuBlendComponent, GpuBlendFactor,
    GpuBlendOperation, GpuBlendState, GpuBufferDesc, GpuBufferId, GpuBufferUsage, GpuCanvasBacking, GpuCanvasSurface,
    GpuColorAttachment, GpuColorTargetState, GpuColorWrite, GpuCommand, GpuCompareFunction, GpuCompilationMessage,
    GpuCompilationMessageKind, GpuCompileId, GpuComputePassCmd, GpuComputePipelineDesc, GpuComputePipelineId, GpuCullMode,
    GpuDepthStencilAttachment, GpuDepthStencilState, GpuDeviceEvent, GpuDeviceId, GpuFilterMode, GpuFrontFace,
    GpuIndexFormat, GpuLoadOp, GpuPrimitiveTopology, GpuRenderPassCmd, GpuRenderPipelineDesc, GpuRenderPipelineId,
    GpuRenderTarget, GpuResourceBinding, GpuSamplerDesc, GpuShaderId, GpuShaderStage, GpuShaderVarType,
    GpuStencilFaceState, GpuStencilOperation, GpuStoreOp, GpuSurfaceId, GpuSurfaceLease,
    GpuTexDataLayout, GpuTextureAspect, GpuTextureCopyEndpoint, GpuTextureCopyOp, GpuTextureDesc, GpuTextureDimension,
    GpuTextureFormat, GpuTextureId, GpuTextureSampleType, GpuTextureUsage, GpuTextureViewDimension, GpuTextureWriteDst,
    GpuVertexAttribute, GpuVertexBufferLayout, GpuVertexFormat, GpuVertexStepMode, OriginGpuId, ReadbackTarget,
    WebGlActiveAttrib, WebGlActiveUniform, WebGlActiveUniformBlock, WebGlProgramCompileReq, WebGlProgramReflection,
    WebGlShaderVersion, WgslEntryPointInfo, WgslModuleReflection, WgslOverrideInfo, WEBGL_POINT_SIZE_RANGE,
    GLSL_EXT_ALL_WEBGL1, GLSL_EXT_ANGLE_MULTI_DRAW, GLSL_EXT_EXT_CONSERVATIVE_DEPTH,
    GLSL_EXT_EXT_DRAW_BUFFERS, GLSL_EXT_EXT_FRAG_DEPTH, GLSL_EXT_NV_NOPERSPECTIVE,
    GLSL_EXT_EXT_SHADER_TEXTURE_LOD, GLSL_EXT_OES_STANDARD_DERIVATIVES,
    GLSL_EXT_ANGLE_CLIP_CULL_DISTANCE, GLSL_EXT_OES_MULTISAMPLE_INTERPOLATION, GLSL_EXT_OES_SAMPLE_VARIABLES,
    WEBGL_MAX_CLIP_DISTANCES, WEBGL_MAX_SAMPLES,
};
pub use input::{CursorKind, PageCommand, PageEvent, WebInputEvent};
pub use media::{
    AudioAutoplayPolicy, AudioOutputHandle, AudioOutputSlot, AudioRenderSource, MediaAudioTap, SinkClockMode, VideoFrameStamp,
    VideoHandle, VideoPresentedMeta, VideoRtpMeta, VideoSinkRefusal, VideoSurfaceControl, VideoSurfaceEnds, VideoSurfaceSink,
    VideoSurfaceSource, WebAudioPermissionStore, WebAudioPolicy,
};
pub use media_store::{CodedFrame, FrameIndex};
pub use rtc::{
    ActiveCaptureState, AudioCaptureHandle, AudioCaptureParams, CapturedAudioChunk,
    CapturedVideoFrame, IcePrivacyPolicy, LiveAudioOutputSink, MediaAccessRequest,
    MediaDeviceCapabilities, MediaDeviceHost, MediaDeviceKind, MediaDevicePolicy, PermissionScope,
    RawMediaDeviceInfo, RtcPolicyConfig, VideoCaptureHandle, VideoCaptureParams, WebRtcPolicy,
};
// `scene::EmbeddedSurfacePlacement` stays under its module: the root name is the display list's.
pub use scene::{
    BlockSpliceOp, ClipNode, ClipNodeId, ClipValue, DomNodeKey, EffectNode, EffectNodeId, EffectValue, ExternalSurfaceId,
    InternedFontId, LayoutBoxId, PaintBlock, PaintBlockId, PaintItem, PaintPlan3d, Plane3d, PropertyIndex, PropertyNodeKey,
    PropertyRef, PropertyTree, ResourceGenRef, Scene, SceneCommit, SceneDelta, SceneError, SceneHead, SceneLimits,
    SceneRejection, SceneResource, ScrollKey, ScrollNode, ScrollNodeId, ScrollRangeAndOffset, ScrollSync, ScrollportCoverage,
    StickyConstraint, StickyInsets, SyncScrolls, TransformNode, TransformNodeId, TransformOp, TransformValue, WheelAxis, WheelHandling,
    WheelRegion,
};
pub use scrollbars::{ScrollTrack, Scrollbars};
pub use text::{spacing_clusters, FixedTextMeasurer, FontMetrics, FontSpec, TextMeasurer};
