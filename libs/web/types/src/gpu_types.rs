#![forbid(unsafe_code)]

use std::fmt;
use std::sync::Arc;

// --- Plain resource identifiers (IPC-safe opaque u64 handles) ---

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)] pub struct OriginGpuId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)] pub struct GpuDeviceId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)] pub struct GpuSurfaceId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)] pub struct GpuBufferId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)] pub struct GpuTextureId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)] pub struct GpuShaderId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)] pub struct GpuRenderPipelineId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)] pub struct GpuComputePipelineId(pub u64);

// --- Usage & stage bitmasks ---

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GpuBufferUsage(pub u32);

impl GpuBufferUsage {
    pub const MAP_READ: Self = Self(0x0001);
    pub const MAP_WRITE: Self = Self(0x0002);
    pub const COPY_SRC: Self = Self(0x0004);
    pub const COPY_DST: Self = Self(0x0008);
    pub const INDEX: Self = Self(0x0010);
    pub const VERTEX: Self = Self(0x0020);
    pub const UNIFORM: Self = Self(0x0040);
    pub const STORAGE: Self = Self(0x0080);
    pub const INDIRECT: Self = Self(0x0100);
    pub const QUERY_RESOLVE: Self = Self(0x0200);
    pub const fn contains(self, other: Self) -> bool { (self.0 & other.0) == other.0 }
    pub const fn union(self, other: Self) -> Self { Self(self.0 | other.0) }
    pub const fn is_empty(self) -> bool { self.0 == 0 }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GpuTextureUsage(pub u32);

impl GpuTextureUsage {
    pub const COPY_SRC: Self = Self(0x01);
    pub const COPY_DST: Self = Self(0x02);
    pub const TEXTURE_BINDING: Self = Self(0x04);
    pub const STORAGE_BINDING: Self = Self(0x08);
    pub const RENDER_ATTACHMENT: Self = Self(0x10);
    pub const fn contains(self, other: Self) -> bool { (self.0 & other.0) == other.0 }
    pub const fn union(self, other: Self) -> Self { Self(self.0 | other.0) }
    pub const fn is_empty(self) -> bool { self.0 == 0 }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GpuShaderStage(pub u32);

impl GpuShaderStage {
    pub const VERTEX: Self = Self(0x1);
    pub const FRAGMENT: Self = Self(0x2);
    pub const COMPUTE: Self = Self(0x4);
    pub const fn contains(self, other: Self) -> bool { (self.0 & other.0) == other.0 }
    pub const fn union(self, other: Self) -> Self { Self(self.0 | other.0) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuColorWrite(pub u8);

impl GpuColorWrite {
    pub const NONE: Self = Self(0x0);
    pub const RED: Self = Self(0x1);
    pub const GREEN: Self = Self(0x2);
    pub const BLUE: Self = Self(0x4);
    pub const ALPHA: Self = Self(0x8);
    pub const ALL: Self = Self(0xF);
    pub const fn contains(self, other: Self) -> bool { (self.0 & other.0) == other.0 }
    pub const fn union(self, other: Self) -> Self { Self(self.0 | other.0) }
}

impl Default for GpuColorWrite {
    fn default() -> Self { Self::ALL }
}

// --- Texture formats & dimensions ---

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuTextureFormat {
    R8Unorm, R8Snorm, R8Uint, R8Sint,
    R16Uint, R16Sint, R16Float,
    Rg8Unorm, Rg8Snorm, Rg8Uint, Rg8Sint,
    R32Uint, R32Sint, R32Float,
    Rg16Uint, Rg16Sint, Rg16Float,
    #[default]
    Rgba8Unorm, Rgba8UnormSrgb, Rgba8Snorm, Rgba8Uint, Rgba8Sint,
    Bgra8Unorm, Bgra8UnormSrgb,
    Rgb10a2Unorm, Rg11b10Ufloat,
    Rg32Uint, Rg32Sint, Rg32Float,
    Rgba16Uint, Rgba16Sint, Rgba16Float,
    Rgba32Uint, Rgba32Sint, Rgba32Float,
    Depth16Unorm, Depth24Plus, Depth24PlusStencil8, Depth32Float, Depth32FloatStencil8, Stencil8,
    Bc1RgbaUnorm, Bc1RgbaUnormSrgb, Bc3RgbaUnorm, Bc3RgbaUnormSrgb,
    Bc5RgUnorm, Bc7RgbaUnorm, Bc7RgbaUnormSrgb, Astc4x4Unorm, Astc4x4UnormSrgb,
}

impl GpuTextureFormat {
    /// Uncompressed texel byte size (`None` for block-compressed formats).
    pub const fn bytes_per_pixel(self) -> Option<u32> {
        use GpuTextureFormat::*;
        match self {
            R8Unorm | R8Snorm | R8Uint | R8Sint | Stencil8 => Some(1),
            R16Uint | R16Sint | R16Float | Rg8Unorm | Rg8Snorm | Rg8Uint | Rg8Sint | Depth16Unorm => Some(2),
            R32Uint | R32Sint | R32Float | Rg16Uint | Rg16Sint | Rg16Float | Rgba8Unorm | Rgba8UnormSrgb
            | Rgba8Snorm | Rgba8Uint | Rgba8Sint | Bgra8Unorm | Bgra8UnormSrgb | Rgb10a2Unorm | Rg11b10Ufloat
            | Depth24Plus | Depth24PlusStencil8 | Depth32Float => Some(4),
            Rg32Uint | Rg32Sint | Rg32Float | Rgba16Uint | Rgba16Sint | Rgba16Float | Depth32FloatStencil8 => Some(8),
            Rgba32Uint | Rgba32Sint | Rgba32Float => Some(16),
            Bc1RgbaUnorm | Bc1RgbaUnormSrgb | Bc3RgbaUnorm | Bc3RgbaUnormSrgb | Bc5RgUnorm | Bc7RgbaUnorm
            | Bc7RgbaUnormSrgb | Astc4x4Unorm | Astc4x4UnormSrgb => None,
        }
    }

    pub const fn has_depth(self) -> bool {
        matches!(
            self,
            Self::Depth16Unorm | Self::Depth24Plus | Self::Depth24PlusStencil8
            | Self::Depth32Float | Self::Depth32FloatStencil8
        )
    }

    pub const fn has_stencil(self) -> bool {
        matches!(self, Self::Stencil8 | Self::Depth24PlusStencil8 | Self::Depth32FloatStencil8)
    }

    pub const fn is_depth_stencil(self) -> bool { self.has_depth() || self.has_stencil() }

    pub const fn is_srgb(self) -> bool {
        matches!(
            self,
            Self::Rgba8UnormSrgb | Self::Bgra8UnormSrgb | Self::Bc1RgbaUnormSrgb
            | Self::Bc3RgbaUnormSrgb | Self::Bc7RgbaUnormSrgb | Self::Astc4x4UnormSrgb
        )
    }

    pub const fn is_compressed(self) -> bool { self.bytes_per_pixel().is_none() }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuTextureDimension { D1, #[default] D2, D3 }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuTextureViewDimension { D1, #[default] D2, D2Array, Cube, CubeArray, D3 }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuTextureAspect { #[default] All, StencilOnly, DepthOnly }

// --- Canvas presentation & surface lease (mirrors `media::FrameLease`) ---

/// Releases a presented 3D canvas swapchain slot back to the GPU backend once the
/// compositor finishes sampling it.
pub trait GpuSurfaceRelease: Send + Sync {
    fn record_gpu_read_fence(&self, _fence: u64) {}
    fn read_rgba8(&self) -> Option<(u32, u32, Vec<u8>)> { None }
}

/// Ref-counted swapchain lease kept alive by `WebResourceStore` for a 2-frame ring.
#[derive(Clone)]
pub struct GpuSurfaceLease(Arc<dyn GpuSurfaceRelease>);

impl GpuSurfaceLease {
    pub fn new(release: Arc<dyn GpuSurfaceRelease>) -> Self { Self(release) }
    pub fn record_gpu_read_fence(&self, fence: u64) { self.0.record_gpu_read_fence(fence); }
    pub fn read_rgba8(&self) -> Option<(u32, u32, Vec<u8>)> { self.0.read_rgba8() }
}

impl fmt::Debug for GpuSurfaceLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("GpuSurfaceLease(..)") }
}

/// Offscreen 3D canvas swapchain configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CanvasSurfaceDesc {
    pub width: u32,
    pub height: u32,
    pub format: GpuTextureFormat,
    pub alpha: bool,
    pub depth: bool,
    pub stencil: bool,
    pub antialias: bool,
    pub premultiplied_alpha: bool,
    pub preserve_drawing_buffer: bool,
}

impl Default for CanvasSurfaceDesc {
    fn default() -> Self {
        Self {
            width: 300,
            height: 150,
            format: GpuTextureFormat::Bgra8Unorm,
            alpha: true,
            depth: true,
            stencil: false,
            antialias: true,
            premultiplied_alpha: true,
            preserve_drawing_buffer: false,
        }
    }
}

/// Backing storage of a presented 3D canvas frame crossing `runtime` -> `renderer`.
#[derive(Clone, Debug)]
pub enum GpuCanvasBacking {
    /// Zero-copy native shared GPU texture (`IOSurfaceID` / Vulkan ticket / DXGI handle).
    SharedNative { handle: u64, flip_y: bool },
    /// CPU RGBA8 fallback (headless, software rasterizer, or platforms without texture sharing).
    CpuRgba8 { pixels: Arc<Vec<u8>>, flip_y: bool },
}

/// One presented 3D canvas frame ready for CSS compositing.
///
/// Field drop order is significant: `backing` drops before `lease` so the swapchain
/// slot is not reused until every reference to its backing has been released.
#[derive(Clone, Debug)]
pub struct GpuCanvasSurface {
    pub frame_id: u64,
    pub width: u32,
    pub height: u32,
    pub backing: GpuCanvasBacking,
    pub lease: Option<GpuSurfaceLease>,
}

impl PartialEq for GpuCanvasSurface {
    fn eq(&self, other: &Self) -> bool {
        let same_backing = match (&self.backing, &other.backing) {
            (GpuCanvasBacking::SharedNative { handle: a, flip_y: fa }, GpuCanvasBacking::SharedNative { handle: b, flip_y: fb }) => {
                a == b && fa == fb
            }
            (GpuCanvasBacking::CpuRgba8 { pixels: a, flip_y: fa }, GpuCanvasBacking::CpuRgba8 { pixels: b, flip_y: fb }) => {
                fa == fb && (Arc::ptr_eq(a, b) || a == b)
            }
            _ => false,
        };
        self.frame_id == other.frame_id && self.width == other.width && self.height == other.height && same_backing
    }
}

impl Eq for GpuCanvasSurface {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReadbackTarget {
    Canvas(GpuSurfaceId),
    Texture { id: GpuTextureId, mip_level: u32, array_layer: u32 },
}

// --- Buffer & texture descriptors and transfer ops ---

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuBufferDesc {
    pub size: u64,
    pub usage: GpuBufferUsage,
    pub label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuTextureDesc {
    pub width: u32,
    pub height: u32,
    pub depth_or_array_layers: u32,
    pub mip_level_count: u32,
    pub sample_count: u32,
    pub dimension: GpuTextureDimension,
    pub format: GpuTextureFormat,
    pub usage: GpuTextureUsage,
    pub is_cubemap: bool,
    pub label: Option<String>,
}

impl Default for GpuTextureDesc {
    fn default() -> Self {
        Self {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
            mip_level_count: 1,
            sample_count: 1,
            dimension: GpuTextureDimension::D2,
            format: GpuTextureFormat::Rgba8Unorm,
            usage: GpuTextureUsage::TEXTURE_BINDING.union(GpuTextureUsage::COPY_DST),
            is_cubemap: false,
            label: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuTextureWriteDst {
    pub texture: GpuTextureId,
    pub mip_level: u32,
    pub origin: [u32; 3],
    pub aspect: GpuTextureAspect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuTexDataLayout {
    pub offset: u64,
    pub bytes_per_row: Option<u32>,
    pub rows_per_image: Option<u32>,
    pub width: u32,
    pub height: u32,
    pub depth_or_array_layers: u32,
    pub flip_y: bool,
    pub premultiply_alpha: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GpuTextureCopyEndpoint {
    Texture { texture: GpuTextureId, mip_level: u32, origin: [u32; 3], aspect: GpuTextureAspect },
    Buffer { buffer: GpuBufferId, offset: u64, bytes_per_row: Option<u32>, rows_per_image: Option<u32> },
    Canvas(GpuSurfaceId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuTextureCopyOp {
    pub src: GpuTextureCopyEndpoint,
    pub dst: GpuTextureCopyEndpoint,
    pub extent: [u32; 3],
    pub linear_filter: bool,
}

// --- Sampler, blend, depth/stencil, primitive & vertex layout state ---

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuFilterMode { #[default] Nearest, Linear }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuAddressMode { #[default] ClampToEdge, Repeat, MirrorRepeat }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuCompareFunction { Never, Less, Equal, LessEqual, Greater, NotEqual, GreaterEqual, #[default] Always }

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuSamplerDesc {
    pub address_mode_u: GpuAddressMode,
    pub address_mode_v: GpuAddressMode,
    pub address_mode_w: GpuAddressMode,
    pub mag_filter: GpuFilterMode,
    pub min_filter: GpuFilterMode,
    pub mipmap_filter: GpuFilterMode,
    pub lod_min_clamp: f32,
    pub lod_max_clamp: f32,
    pub compare: Option<GpuCompareFunction>,
    pub max_anisotropy: u16,
}

impl Default for GpuSamplerDesc {
    fn default() -> Self {
        Self {
            address_mode_u: GpuAddressMode::ClampToEdge,
            address_mode_v: GpuAddressMode::ClampToEdge,
            address_mode_w: GpuAddressMode::ClampToEdge,
            mag_filter: GpuFilterMode::Nearest,
            min_filter: GpuFilterMode::Nearest,
            mipmap_filter: GpuFilterMode::Nearest,
            lod_min_clamp: 0.0,
            lod_max_clamp: 32.0,
            compare: None,
            max_anisotropy: 1,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuPrimitiveTopology { PointList, LineList, LineStrip, #[default] TriangleList, TriangleStrip }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuFrontFace { #[default] Ccw, Cw }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuCullMode { #[default] None, Front, Back }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GpuIndexFormat { Uint16, Uint32 }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuBlendFactor {
    Zero, #[default] One, Src, OneMinusSrc, SrcAlpha, OneMinusSrcAlpha,
    Dst, OneMinusDst, DstAlpha, OneMinusDstAlpha, SrcAlphaSaturated, Constant, OneMinusConstant,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuBlendOperation { #[default] Add, Subtract, ReverseSubtract, Min, Max }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuBlendComponent {
    pub src_factor: GpuBlendFactor,
    pub dst_factor: GpuBlendFactor,
    pub operation: GpuBlendOperation,
}

impl Default for GpuBlendComponent {
    fn default() -> Self {
        Self { src_factor: GpuBlendFactor::One, dst_factor: GpuBlendFactor::Zero, operation: GpuBlendOperation::Add }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GpuBlendState { pub color: GpuBlendComponent, pub alpha: GpuBlendComponent }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuColorTargetState {
    pub format: GpuTextureFormat,
    pub blend: Option<GpuBlendState>,
    pub write_mask: GpuColorWrite,
}

impl Default for GpuColorTargetState {
    fn default() -> Self {
        Self { format: GpuTextureFormat::Bgra8Unorm, blend: None, write_mask: GpuColorWrite::ALL }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuStencilOperation {
    #[default] Keep, Zero, Replace, Invert, IncrementClamp, DecrementClamp, IncrementWrap, DecrementWrap,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GpuStencilFaceState {
    pub compare: GpuCompareFunction,
    pub fail_op: GpuStencilOperation,
    pub depth_fail_op: GpuStencilOperation,
    pub pass_op: GpuStencilOperation,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuDepthStencilState {
    pub format: GpuTextureFormat,
    pub depth_write_enabled: bool,
    pub depth_compare: GpuCompareFunction,
    pub stencil_front: GpuStencilFaceState,
    pub stencil_back: GpuStencilFaceState,
    pub stencil_read_mask: u32,
    pub stencil_write_mask: u32,
    pub depth_bias: i32,
    pub depth_bias_slope_scale: f32,
    pub depth_bias_clamp: f32,
}

impl Default for GpuDepthStencilState {
    fn default() -> Self {
        Self {
            format: GpuTextureFormat::Depth24PlusStencil8,
            depth_write_enabled: false,
            depth_compare: GpuCompareFunction::Always,
            stencil_front: GpuStencilFaceState::default(),
            stencil_back: GpuStencilFaceState::default(),
            stencil_read_mask: 0xFF,
            stencil_write_mask: 0xFF,
            depth_bias: 0,
            depth_bias_slope_scale: 0.0,
            depth_bias_clamp: 0.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GpuVertexFormat {
    Uint8, Uint8x2, Uint8x3, Uint8x4,
    Sint8, Sint8x2, Sint8x3, Sint8x4,
    Unorm8, Unorm8x2, Unorm8x3, Unorm8x4,
    Snorm8, Snorm8x2, Snorm8x3, Snorm8x4,
    Uint16, Uint16x2, Uint16x3, Uint16x4,
    Sint16, Sint16x2, Sint16x3, Sint16x4,
    Unorm16, Unorm16x2, Unorm16x3, Unorm16x4,
    Snorm16, Snorm16x2, Snorm16x3, Snorm16x4,
    Float16, Float16x2, Float16x3, Float16x4,
    Float32, Float32x2, Float32x3, Float32x4,
    Uint32, Uint32x2, Uint32x3, Uint32x4,
    Sint32, Sint32x2, Sint32x3, Sint32x4,
    Unorm10_10_10_2,
}

impl GpuVertexFormat {
    pub const fn byte_size(self) -> u32 {
        use GpuVertexFormat::*;
        match self {
            Uint8 | Sint8 | Unorm8 | Snorm8 => 1,
            Uint8x2 | Sint8x2 | Unorm8x2 | Snorm8x2 | Uint16 | Sint16 | Unorm16 | Snorm16 | Float16 => 2,
            Uint8x3 | Sint8x3 | Unorm8x3 | Snorm8x3 => 3,
            Uint8x4 | Sint8x4 | Unorm8x4 | Snorm8x4 | Uint16x2 | Sint16x2 | Unorm16x2 | Snorm16x2
            | Float16x2 | Float32 | Uint32 | Sint32 | Unorm10_10_10_2 => 4,
            Uint16x3 | Sint16x3 | Unorm16x3 | Snorm16x3 | Float16x3 => 6,
            Uint16x4 | Sint16x4 | Unorm16x4 | Snorm16x4 | Float16x4 | Float32x2 | Uint32x2 | Sint32x2 => 8,
            Float32x3 | Uint32x3 | Sint32x3 => 12,
            Float32x4 | Uint32x4 | Sint32x4 => 16,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuVertexStepMode {
    #[default]
    Vertex,
    /// Advances once every `divisor` instances (`divisor == 1` for WebGPU `instance`).
    Instance { divisor: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuVertexAttribute {
    pub format: GpuVertexFormat,
    pub offset: u64,
    pub shader_location: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuVertexBufferLayout {
    pub array_stride: u64,
    pub step_mode: GpuVertexStepMode,
    pub attributes: Vec<GpuVertexAttribute>,
}

// --- Shader compilation requests & reflection ---

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WebGlShaderVersion { #[default] Es100, Es300 }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebGlProgramCompileReq {
    pub vertex_source: String,
    pub fragment_source: String,
    pub explicit_attrib_locations: Vec<(String, u32)>,
    pub is_webgl2: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GpuShaderVarType {
    Bool, Int, Uint, Float,
    Vec2, Vec3, Vec4, IVec2, IVec3, IVec4, UVec2, UVec3, UVec4, BVec2, BVec3, BVec4,
    Mat2, Mat3, Mat4, Mat2x3, Mat2x4, Mat3x2, Mat3x4, Mat4x2, Mat4x3,
    Sampler2d, SamplerCube, Sampler3d, Sampler2dArray, Sampler2dShadow, SamplerCubeShadow, Sampler2dArrayShadow,
    ISampler2d, USampler2d, ISampler3d, USampler3d, ISampler2dArray, USampler2dArray,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebGlActiveAttrib {
    pub name: String,
    pub location: u32,
    pub var_type: GpuShaderVarType,
    pub size: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebGlActiveUniform {
    pub name: String,
    pub location: i32,
    pub var_type: GpuShaderVarType,
    pub size: u32,
    pub byte_offset: u32,
    pub array_stride: u32,
    pub matrix_stride: u32,
    pub block_index: i32,
    pub sampler_slot: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebGlActiveUniformBlock {
    pub name: String,
    pub index: u32,
    pub byte_size: u32,
    pub ubo_slot: u32,
    pub active_uniform_indices: Vec<u32>,
    pub referenced_by_vertex: bool,
    pub referenced_by_fragment: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebGlProgramReflection {
    pub version: WebGlShaderVersion,
    pub attributes: Vec<WebGlActiveAttrib>,
    pub uniforms: Vec<WebGlActiveUniform>,
    pub uniform_blocks: Vec<WebGlActiveUniformBlock>,
    pub default_uniform_block_bytes: u32,
    pub rt_uniform_offset: Option<u32>,
    pub frag_y_uniform_offset: Option<u32>,
    pub info_log: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GpuTextureSampleType { Float, UnfilterableFloat, Depth, Sint, Uint }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GpuBindingType {
    UniformBuffer { has_dynamic_offset: bool, min_binding_size: u64 },
    StorageBuffer { read_only: bool, has_dynamic_offset: bool, min_binding_size: u64 },
    Sampler { comparison: bool, non_filtering: bool },
    Texture { dimension: GpuTextureViewDimension, sample_type: GpuTextureSampleType, multisampled: bool },
    StorageTexture { format: GpuTextureFormat, dimension: GpuTextureViewDimension, read_write: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuBindGroupLayoutEntry {
    pub binding: u32,
    pub visibility: GpuShaderStage,
    pub ty: GpuBindingType,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GpuCompilationMessageKind { Error, Warning, Info }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuCompilationMessage {
    pub message: String,
    pub kind: GpuCompilationMessageKind,
    pub line_num: u32,
    pub line_pos: u32,
    pub offset: u32,
    pub length: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WgslEntryPointInfo {
    pub name: String,
    pub stage: GpuShaderStage,
    pub workgroup_size: [u32; 3],
    pub bind_groups: Vec<(u32, Vec<GpuBindGroupLayoutEntry>)>,
    pub vertex_locations: Vec<u32>,
    pub color_outputs: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WgslOverrideInfo {
    pub name: String,
    pub id: Option<u32>,
    pub default_value: f64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct WgslModuleReflection {
    pub entry_points: Vec<WgslEntryPointInfo>,
    pub overrides: Vec<WgslOverrideInfo>,
    pub messages: Vec<GpuCompilationMessage>,
}

// --- Pipeline descriptors ---

#[derive(Clone, Debug, PartialEq)]
pub struct GpuRenderPipelineDesc {
    pub shader: GpuShaderId,
    /// The fragment stage's module when it differs from `shader` (WebGPU pipelines whose
    /// `fragment.module` is a separate `GPUShaderModule`); `None` uses `shader` for both.
    pub fragment_shader: Option<GpuShaderId>,
    pub vertex_entry: String,
    pub fragment_entry: Option<String>,
    pub vertex_constants: Vec<(String, f64)>,
    pub fragment_constants: Vec<(String, f64)>,
    pub vertex_buffers: Vec<GpuVertexBufferLayout>,
    pub topology: GpuPrimitiveTopology,
    pub strip_index_format: Option<GpuIndexFormat>,
    pub front_face: GpuFrontFace,
    pub cull_mode: GpuCullMode,
    pub unclipped_depth: bool,
    pub depth_stencil: Option<GpuDepthStencilState>,
    pub color_targets: Vec<GpuColorTargetState>,
    pub sample_count: u32,
    pub sample_mask: u32,
    pub alpha_to_coverage: bool,
    pub is_webgl: bool,
    pub label: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GpuComputePipelineDesc {
    pub shader: GpuShaderId,
    pub entry_point: String,
    pub constants: Vec<(String, f64)>,
    pub label: Option<String>,
}

// --- Command recording & device events ---

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GpuLoadOp<T> { Load, Clear(T) }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuStoreOp { #[default] Store, Discard }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GpuRenderTarget {
    Canvas(GpuSurfaceId),
    Texture { texture: GpuTextureId, mip_level: u32, array_layer: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuColorAttachment {
    pub target: GpuRenderTarget,
    pub resolve_target: Option<GpuRenderTarget>,
    pub load_op: GpuLoadOp<[f64; 4]>,
    pub store_op: GpuStoreOp,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuDepthStencilAttachment {
    pub target: GpuRenderTarget,
    pub depth_load_op: Option<GpuLoadOp<f32>>,
    pub depth_store_op: Option<GpuStoreOp>,
    pub depth_read_only: bool,
    pub stencil_load_op: Option<GpuLoadOp<u32>>,
    pub stencil_store_op: Option<GpuStoreOp>,
    pub stencil_read_only: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum GpuResourceBinding {
    UniformBuffer { group: u32, binding: u32, buffer: GpuBufferId, offset: u64, size: Option<u64> },
    StorageBuffer { group: u32, binding: u32, buffer: GpuBufferId, offset: u64, size: Option<u64>, read_only: bool },
    Texture {
        group: u32, binding: u32, texture: GpuTextureId, base_mip: u32, mip_count: u32,
        base_layer: u32, layer_count: u32, dimension: GpuTextureViewDimension,
    },
    Sampler { group: u32, binding: u32, sampler: GpuSamplerDesc },
    /// Synthetic uniform block upload (used by WebGL loose uniforms `MpWebGlUniforms`).
    InlineUniforms { slot: u32, bytes: Vec<u8> },
}

#[derive(Clone, Debug, PartialEq)]
pub enum GpuRenderPassCmd {
    SetPipeline(GpuRenderPipelineId),
    SetBindings(Vec<GpuResourceBinding>),
    SetVertexBuffer { slot: u32, buffer: GpuBufferId, offset: u64, size: Option<u64> },
    SetConstantVertexAttrib { location: u32, values: [f32; 4] },
    SetIndexBuffer { buffer: GpuBufferId, format: GpuIndexFormat, offset: u64, size: Option<u64> },
    SetViewport { x: f32, y: f32, width: f32, height: f32, min_depth: f32, max_depth: f32 },
    SetScissorRect { x: u32, y: u32, width: u32, height: u32 },
    SetBlendConstant([f32; 4]),
    SetStencilReference(u32),
    Draw { vertex_count: u32, instance_count: u32, first_vertex: u32, first_instance: u32 },
    DrawIndexed { index_count: u32, instance_count: u32, first_index: u32, base_vertex: i32, first_instance: u32 },
    DrawIndirect { indirect_buffer: GpuBufferId, indirect_offset: u64 },
    DrawIndexedIndirect { indirect_buffer: GpuBufferId, indirect_offset: u64 },
}

#[derive(Clone, Debug, PartialEq)]
pub enum GpuComputePassCmd {
    SetPipeline(GpuComputePipelineId),
    SetBindings(Vec<GpuResourceBinding>),
    DispatchWorkgroups { x: u32, y: u32, z: u32 },
    DispatchWorkgroupsIndirect { indirect_buffer: GpuBufferId, indirect_offset: u64 },
}

#[derive(Clone, Debug, PartialEq)]
pub enum GpuCommand {
    RenderPass {
        color_attachments: Vec<GpuColorAttachment>,
        depth_stencil_attachment: Option<GpuDepthStencilAttachment>,
        commands: Vec<GpuRenderPassCmd>,
        label: Option<String>,
    },
    ComputePass { commands: Vec<GpuComputePassCmd>, label: Option<String> },
    CopyBufferToBuffer { src: GpuBufferId, src_offset: u64, dst: GpuBufferId, dst_offset: u64, size: u64 },
    ClearBuffer { buffer: GpuBufferId, offset: u64, size: u64 },
    CopyTexture(GpuTextureCopyOp),
    GenerateMipmaps(GpuTextureId),
    SignalFence(u64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpuDeviceEvent {
    SubmissionComplete { fence_id: u64 },
    DeviceLost { reason: String },
    ValidationError(String),
    OutOfMemoryError(String),
}
