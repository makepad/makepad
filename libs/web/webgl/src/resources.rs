//! WebGL resource descriptors, state sub-structs, and sampler conversion helpers.

use std::collections::HashMap;

use makepad_js::ObjId;
use makepad_web_types::{
    GpuAddressMode, GpuBufferId, GpuColorAttachment, GpuCompareFunction, GpuDepthStencilAttachment,
    GpuFilterMode, GpuRenderPassCmd, GpuSamplerDesc, GpuShaderId, GpuTextureFormat, GpuTextureId,
    WebGlProgramReflection,
};

use crate::constants as gl;

pub(crate) const MAX_VERTEX_ATTRIBS: usize = 16;
pub(crate) const MAX_TEXTURE_UNITS: usize = 16;
pub(crate) const MAX_COLOR_ATTACHMENTS: usize = 4;
pub(crate) const MAX_UBO_BINDINGS: usize = 16;
pub(crate) const UBO_OFFSET_ALIGNMENT: u64 = 256;

#[derive(Clone, Debug)]
pub(crate) struct GlBuffer {
    pub gpu_id: Option<GpuBufferId>,
    pub size: u64,
    pub usage_hint: u32,
    pub target_kind: Option<u32>,
    /// CPU shadow for `ELEMENT_ARRAY_BUFFER` (`LINE_LOOP`/`TRIANGLE_FAN`/`UNSIGNED_BYTE`).
    pub index_shadow: Option<Vec<u8>>,
    pub deleted: bool,
    pub js_obj: Option<ObjId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VertexAttribState {
    pub enabled: bool,
    pub buffer: Option<u64>,
    pub size: u32,
    pub ty: u32,
    pub normalized: bool,
    pub integer: bool,
    pub stride: u32,
    pub offset: u64,
    pub divisor: u32,
}

impl Default for VertexAttribState {
    fn default() -> Self {
        Self {
            enabled: false,
            buffer: None,
            size: 4,
            ty: gl::FLOAT,
            normalized: false,
            integer: false,
            stride: 0,
            offset: 0,
            divisor: 0,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct GlVao {
    pub element_array_buffer: Option<u64>,
    pub attribs: [VertexAttribState; MAX_VERTEX_ATTRIBS],
    pub deleted: bool,
    pub js_obj: Option<ObjId>,
}

impl Default for GlVao {
    fn default() -> Self {
        Self {
            element_array_buffer: None,
            attribs: [VertexAttribState::default(); MAX_VERTEX_ATTRIBS],
            deleted: false,
            js_obj: None,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct GlTexture {
    pub target: Option<u32>,
    pub gpu_id: Option<GpuTextureId>,
    pub format: GpuTextureFormat,
    pub gl_internal_format: u32,
    pub width: u32,
    pub height: u32,
    pub depth_or_layers: u32,
    pub mip_levels: u32,
    pub immutable: bool,
    pub min_filter: u32,
    pub mag_filter: u32,
    pub wrap_s: u32,
    pub wrap_t: u32,
    pub wrap_r: u32,
    pub base_level: u32,
    pub max_level: u32,
    pub min_lod: f32,
    pub max_lod: f32,
    pub compare_mode: u32,
    pub compare_func: u32,
    pub max_anisotropy: f32,
    pub origin_clean: bool,
    pub deleted: bool,
    pub js_obj: Option<ObjId>,
}

impl GlTexture {
    pub(crate) fn new(js_obj: Option<ObjId>) -> Self {
        Self {
            target: None,
            gpu_id: None,
            format: GpuTextureFormat::Rgba8Unorm,
            gl_internal_format: gl::RGBA,
            width: 0,
            height: 0,
            depth_or_layers: 1,
            mip_levels: 1,
            immutable: false,
            min_filter: gl::NEAREST_MIPMAP_LINEAR,
            mag_filter: gl::LINEAR,
            wrap_s: gl::REPEAT,
            wrap_t: gl::REPEAT,
            wrap_r: gl::REPEAT,
            base_level: 0,
            max_level: 1000,
            min_lod: -1000.0,
            max_lod: 1000.0,
            compare_mode: gl::NONE,
            compare_func: gl::LEQUAL,
            max_anisotropy: 1.0,
            origin_clean: true,
            deleted: false,
            js_obj,
        }
    }

    pub(crate) fn sampler_desc(&self) -> GpuSamplerDesc {
        gl_params_to_sampler(
            self.min_filter,
            self.mag_filter,
            self.wrap_s,
            self.wrap_t,
            self.wrap_r,
            self.min_lod,
            self.max_lod,
            self.compare_mode,
            self.compare_func,
            self.max_anisotropy,
        )
    }
}

#[derive(Clone, Debug)]
pub(crate) struct GlSampler {
    pub min_filter: u32,
    pub mag_filter: u32,
    pub wrap_s: u32,
    pub wrap_t: u32,
    pub wrap_r: u32,
    pub min_lod: f32,
    pub max_lod: f32,
    pub compare_mode: u32,
    pub compare_func: u32,
    pub max_anisotropy: f32,
    pub deleted: bool,
    pub js_obj: Option<ObjId>,
}

impl GlSampler {
    pub(crate) fn new(js_obj: Option<ObjId>) -> Self {
        Self {
            min_filter: gl::NEAREST_MIPMAP_LINEAR,
            mag_filter: gl::LINEAR,
            wrap_s: gl::REPEAT,
            wrap_t: gl::REPEAT,
            wrap_r: gl::REPEAT,
            min_lod: -1000.0,
            max_lod: 1000.0,
            compare_mode: gl::NONE,
            compare_func: gl::LEQUAL,
            max_anisotropy: 1.0,
            deleted: false,
            js_obj,
        }
    }

    pub(crate) fn sampler_desc(&self) -> GpuSamplerDesc {
        gl_params_to_sampler(
            self.min_filter,
            self.mag_filter,
            self.wrap_s,
            self.wrap_t,
            self.wrap_r,
            self.min_lod,
            self.max_lod,
            self.compare_mode,
            self.compare_func,
            self.max_anisotropy,
        )
    }
}

#[derive(Clone, Debug)]
pub(crate) struct GlRenderbuffer {
    pub gpu_id: Option<GpuTextureId>,
    pub gl_internal_format: u32,
    pub format: GpuTextureFormat,
    pub width: u32,
    pub height: u32,
    pub samples: u32,
    pub deleted: bool,
    pub js_obj: Option<ObjId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FboAttachment {
    Texture { tex_id: u64, textarget: u32, level: u32, layer: u32 },
    Renderbuffer { rbo_id: u64 },
}

#[derive(Clone, Debug)]
pub(crate) struct GlFramebuffer {
    pub color: [Option<FboAttachment>; MAX_COLOR_ATTACHMENTS],
    pub depth: Option<FboAttachment>,
    pub stencil: Option<FboAttachment>,
    pub depth_stencil: Option<FboAttachment>,
    pub draw_buffers: [u32; MAX_COLOR_ATTACHMENTS],
    pub read_buffer: u32,
    pub deleted: bool,
    pub js_obj: Option<ObjId>,
}

impl GlFramebuffer {
    pub(crate) fn new(js_obj: Option<ObjId>) -> Self {
        Self {
            color: [None; MAX_COLOR_ATTACHMENTS],
            depth: None,
            stencil: None,
            depth_stencil: None,
            draw_buffers: [gl::COLOR_ATTACHMENT0, gl::NONE, gl::NONE, gl::NONE],
            read_buffer: gl::COLOR_ATTACHMENT0,
            deleted: false,
            js_obj,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct GlShader {
    pub shader_type: u32,
    pub source: String,
    pub compiled: bool,
    pub compile_status: bool,
    pub info_log: String,
    pub deleted: bool,
    pub js_obj: Option<ObjId>,
}

#[derive(Clone, Debug)]
pub(crate) struct UniformLocMeta {
    pub program_id: u64,
    pub link_gen: u32,
    pub uniform_index: usize,
    pub array_element: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct GlProgram {
    pub vert_shader: Option<u64>,
    pub frag_shader: Option<u64>,
    pub explicit_attrib_locations: HashMap<String, u32>,
    pub link_gen: u32,
    pub linked: bool,
    pub link_status: bool,
    pub validate_status: bool,
    pub info_log: String,
    pub gpu_shader: Option<GpuShaderId>,
    pub reflection: WebGlProgramReflection,
    pub default_uniform_data: Vec<u8>,
    pub sampler_units: HashMap<u32, u32>,
    pub ubo_bindings: HashMap<u32, u32>,
    pub transform_feedback_varyings: Vec<String>,
    pub transform_feedback_mode: u32,
    pub deleted: bool,
    pub js_obj: Option<ObjId>,
}

impl GlProgram {
    pub(crate) fn new(js_obj: Option<ObjId>) -> Self {
        Self {
            vert_shader: None,
            frag_shader: None,
            explicit_attrib_locations: HashMap::new(),
            link_gen: 0,
            linked: false,
            link_status: false,
            validate_status: false,
            info_log: String::new(),
            gpu_shader: None,
            reflection: WebGlProgramReflection::default(),
            default_uniform_data: Vec::new(),
            sampler_units: HashMap::new(),
            ubo_bindings: HashMap::new(),
            transform_feedback_varyings: Vec::new(),
            transform_feedback_mode: gl::INTERLEAVED_ATTRIBS,
            deleted: false,
            js_obj,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct GlSync {
    pub fence_id: u64,
    pub signaled: bool,
    pub condition: u32,
    pub flags: u32,
    pub deleted: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct GlQuery {
    pub target: Option<u32>,
    pub active: bool,
    pub deleted: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct GlTransformFeedback {
    pub active: bool,
    pub paused: bool,
    pub deleted: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TextureUnitBindings {
    pub tex_2d: Option<u64>,
    pub tex_cube: Option<u64>,
    pub tex_3d: Option<u64>,
    pub tex_2d_array: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct IndexedBufferBinding {
    pub buffer: Option<u64>,
    pub offset: u64,
    pub size: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PixelStoreState {
    pub unpack_flip_y: bool,
    pub unpack_premultiply_alpha: bool,
    pub unpack_colorspace_conversion: u32,
    pub unpack_alignment: u32,
    pub pack_alignment: u32,
    pub unpack_row_length: u32,
    pub unpack_image_height: u32,
    pub unpack_skip_pixels: u32,
    pub unpack_skip_rows: u32,
    pub unpack_skip_images: u32,
    pub pack_row_length: u32,
    pub pack_skip_pixels: u32,
    pub pack_skip_rows: u32,
}

impl Default for PixelStoreState {
    fn default() -> Self {
        Self {
            unpack_flip_y: false,
            unpack_premultiply_alpha: false,
            unpack_colorspace_conversion: gl::BROWSER_DEFAULT_WEBGL,
            unpack_alignment: 4,
            pack_alignment: 4,
            unpack_row_length: 0,
            unpack_image_height: 0,
            unpack_skip_pixels: 0,
            unpack_skip_rows: 0,
            unpack_skip_images: 0,
            pack_row_length: 0,
            pack_skip_pixels: 0,
            pack_skip_rows: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct StencilFaceGl {
    pub func: u32,
    pub ref_val: i32,
    pub value_mask: u32,
    pub write_mask: u32,
    pub fail: u32,
    pub zfail: u32,
    pub zpass: u32,
}

impl Default for StencilFaceGl {
    fn default() -> Self {
        Self {
            func: gl::ALWAYS,
            ref_val: 0,
            value_mask: 0xFFFF_FFFF,
            write_mask: 0xFFFF_FFFF,
            fail: gl::KEEP,
            zfail: gl::KEEP,
            zpass: gl::KEEP,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PipelineCacheKey {
    pub shader: GpuShaderId,
    pub topology: u8,
    pub front_face_cw: bool,
    pub cull_mode: u8,
    pub depth_test: bool,
    pub depth_write: bool,
    pub depth_func: u32,
    pub depth_bias_factor_bits: u32,
    pub depth_bias_units_bits: u32,
    pub stencil_test: bool,
    pub stencil_front: [u32; 4],
    pub stencil_back: [u32; 4],
    pub stencil_read_mask: u32,
    pub stencil_write_mask: u32,
    pub blend: bool,
    pub blend_src_rgb: u32,
    pub blend_dst_rgb: u32,
    pub blend_src_alpha: u32,
    pub blend_dst_alpha: u32,
    pub blend_eq_rgb: u32,
    pub blend_eq_alpha: u32,
    pub color_mask: u8,
    pub color_formats: [Option<GpuTextureFormat>; MAX_COLOR_ATTACHMENTS],
    pub depth_stencil_format: Option<GpuTextureFormat>,
    pub sample_count: u32,
    pub alpha_to_coverage: bool,
    pub attrib_layout_hash: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct PendingRenderPass {
    pub fbo_id: Option<u64>,
    pub attached_textures: Vec<GpuTextureId>,
    pub color_attachments: Vec<GpuColorAttachment>,
    pub depth_stencil_attachment: Option<GpuDepthStencilAttachment>,
    pub commands: Vec<GpuRenderPassCmd>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn gl_params_to_sampler(
    min_filter: u32,
    mag_filter: u32,
    wrap_s: u32,
    wrap_t: u32,
    wrap_r: u32,
    min_lod: f32,
    max_lod: f32,
    compare_mode: u32,
    compare_func: u32,
    max_anisotropy: f32,
) -> GpuSamplerDesc {
    let map_wrap = |w| match w {
        gl::REPEAT => GpuAddressMode::Repeat,
        gl::MIRRORED_REPEAT => GpuAddressMode::MirrorRepeat,
        _ => GpuAddressMode::ClampToEdge,
    };
    let (min_f, mip_f) = match min_filter {
        gl::LINEAR => (GpuFilterMode::Linear, GpuFilterMode::Nearest),
        gl::NEAREST_MIPMAP_NEAREST => (GpuFilterMode::Nearest, GpuFilterMode::Nearest),
        gl::LINEAR_MIPMAP_NEAREST => (GpuFilterMode::Linear, GpuFilterMode::Nearest),
        gl::NEAREST_MIPMAP_LINEAR => (GpuFilterMode::Nearest, GpuFilterMode::Linear),
        gl::LINEAR_MIPMAP_LINEAR => (GpuFilterMode::Linear, GpuFilterMode::Linear),
        _ => (GpuFilterMode::Nearest, GpuFilterMode::Nearest),
    };
    let mag_f = if mag_filter == gl::LINEAR { GpuFilterMode::Linear } else { GpuFilterMode::Nearest };
    let compare = if compare_mode == gl::COMPARE_REF_TO_TEXTURE {
        Some(match compare_func {
            gl::NEVER => GpuCompareFunction::Never,
            gl::LESS => GpuCompareFunction::Less,
            gl::EQUAL => GpuCompareFunction::Equal,
            gl::LEQUAL => GpuCompareFunction::LessEqual,
            gl::GREATER => GpuCompareFunction::Greater,
            gl::NOTEQUAL => GpuCompareFunction::NotEqual,
            gl::GEQUAL => GpuCompareFunction::GreaterEqual,
            _ => GpuCompareFunction::Always,
        })
    } else {
        None
    };
    GpuSamplerDesc {
        address_mode_u: map_wrap(wrap_s),
        address_mode_v: map_wrap(wrap_t),
        address_mode_w: map_wrap(wrap_r),
        mag_filter: mag_f,
        min_filter: min_f,
        mipmap_filter: mip_f,
        lod_min_clamp: min_lod.max(0.0),
        lod_max_clamp: max_lod.max(min_lod.max(0.0)),
        compare,
        max_anisotropy: max_anisotropy.clamp(1.0, 16.0) as u16,
    }
}
