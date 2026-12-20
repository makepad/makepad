//! WebGL resource descriptors, state sub-structs, and sampler conversion helpers.

use std::collections::{HashMap, HashSet};

use makepad_js::ObjId;
use makepad_web_types::{
    GpuAddressMode, GpuBlendOperation, GpuBufferId, GpuColorAttachment, GpuColorTargetState, GpuCompareFunction,
    GpuCullMode, GpuDepthStencilAttachment, GpuIndexFormat, GpuPrimitiveTopology, GpuStencilFaceState, GpuStencilOperation,
    GpuCompileId, GpuFilterMode, GpuRenderPassCmd, GpuRenderTarget, GpuResourceBinding, GpuSamplerDesc, GpuShaderId, GpuTextureFormat, GpuTextureId,
    WebGlProgramReflection,
};

use crate::constants as gl;

/// The GL and backend enums below correspond one-to-one. Convert at the
/// API boundary so draws and cache lookups can use the typed state directly.
pub(crate) trait GlEnum: Sized {
    fn from_gl(value: u32) -> Option<Self>;
    fn gl(self) -> u32;
}

macro_rules! gl_enum {
    ($ty:ident { $($name:ident => $variant:ident,)* }) => {
        impl GlEnum for $ty {
            fn from_gl(value: u32) -> Option<Self> {
                match value {
                    $(gl::$name => Some(Self::$variant),)*
                    _ => None,
                }
            }

            fn gl(self) -> u32 {
                match self { $(Self::$variant => gl::$name,)* }
            }
        }
    };
}

gl_enum!(GpuBlendOperation {
    FUNC_SUBTRACT => Subtract,
    FUNC_REVERSE_SUBTRACT => ReverseSubtract,
    MIN => Min,
    MAX => Max,
    FUNC_ADD => Add,
});

gl_enum!(GpuCompareFunction {
    NEVER => Never,
    LESS => Less,
    EQUAL => Equal,
    LEQUAL => LessEqual,
    GREATER => Greater,
    NOTEQUAL => NotEqual,
    GEQUAL => GreaterEqual,
    ALWAYS => Always,
});

gl_enum!(GpuStencilOperation {
    ZERO => Zero,
    REPLACE => Replace,
    INVERT => Invert,
    INCR => IncrementClamp,
    DECR => DecrementClamp,
    INCR_WRAP => IncrementWrap,
    DECR_WRAP => DecrementWrap,
    KEEP => Keep,
});

pub(crate) const MAX_VERTEX_ATTRIBS: usize = 16;
pub(crate) const MAX_TEXTURE_UNITS: usize = 32;
pub(crate) const MAX_COLOR_ATTACHMENTS: usize = 8;
pub(crate) const MAX_UBO_BINDINGS: usize = 32;
pub(crate) const MAX_UNIFORM_BLOCKS_PER_STAGE: usize = 16;
pub(crate) const MAX_UNIFORM_BLOCK_SIZE: u32 = 16_384;
pub(crate) const UBO_OFFSET_ALIGNMENT: u64 = 16;
pub(crate) const MAX_TF_INTERLEAVED_COMPONENTS: u64 = 128;

#[derive(Clone, Debug)]
pub(crate) struct GlBuffer {
    pub gpu_id: Option<GpuBufferId>,
    pub size: u64,
    pub usage_hint: u32,
    pub target_kind: Option<u32>,
    /// CPU shadow for `ELEMENT_ARRAY_BUFFER` (`LINE_LOOP`/`TRIANGLE_FAN`/`UNSIGNED_BYTE`).
    pub index_shadow: Option<Vec<u8>>,
    pub index_bounds: std::cell::Cell<Option<IndexBounds>>,
    pub deleted: bool,
    pub js_obj: Option<ObjId>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct IndexBounds {
    offset: usize,
    count: usize,
    element_bytes: usize,
    pub max: Option<u32>,
    pub restart: Option<u32>,
}

impl GlBuffer {
    pub(crate) fn indices(&self, range: IndexBounds) -> Result<impl Iterator<Item = u32> + '_, u32> {
        let IndexBounds { offset, count, element_bytes, .. } = range;
        let end = count.checked_mul(element_bytes).and_then(|n| offset.checked_add(n)).ok_or(gl::INVALID_OPERATION)?;
        let bytes = self.index_shadow.as_ref().and_then(|data| data.get(offset..end)).ok_or(gl::INVALID_OPERATION)?;
        Ok(bytes.chunks_exact(element_bytes).map(|b| match b {
            [x] => u32::from(*x),
            [x, y] => u32::from(u16::from_le_bytes([*x, *y])),
            _ => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        }))
    }

    pub(crate) fn index_bounds(&self, offset: usize, count: usize, element_bytes: usize, webgl2: bool) -> Result<IndexBounds, u32> {
        if let Some(hit) = self.index_bounds.get() {
            if (hit.offset, hit.count, hit.element_bytes) == (offset, count, element_bytes) { return Ok(hit); }
        }
        let restart = webgl2.then_some(match element_bytes { 1 => 255, 2 => 65535, _ => u32::MAX });
        let mut range = IndexBounds { offset, count, element_bytes, max: None, restart: None };
        for index in self.indices(range)? {
            if Some(index) == restart { range.restart = restart; }
            else { range.max = range.max.max(Some(index)); }
        }
        self.index_bounds.set(Some(range));
        Ok(range)
    }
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

#[derive(Clone, Debug, Default)]
pub(crate) struct GlVao {
    pub element_array_buffer: Option<u64>,
    pub attribs: [VertexAttribState; MAX_VERTEX_ATTRIBS],
    pub ever_bound: bool,
    pub js_obj: Option<ObjId>,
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
    pub sampling: Sampling,
    pub base_level: u32,
    pub max_level: u32,
    /// Sampling reads the stencil of a depth-stencil image instead of its depth.
    pub stencil_mode: bool,
    /// Per face (one for 2D, 3D and array textures, six for a cube map), the bit of each
    /// level an upload, copy, storage call or mipmap generation has defined.
    pub defined: [u32; 6],
    pub empty_images: HashMap<(u32, u32), crate::texture_images::EmptyImage>,
    pub upload_types: HashMap<(u32, u32), u32>,
    pub separate_images: HashMap<(u32, u32), crate::texture_images::TextureImage>,
    /// `(mip_level, array_layer)` pairs of a depth/stencil texture allocated with `null` that
    /// still need their WebGL initial `(1.0, 0)` clear on first use.
    pub uninit_ds: Vec<(u32, u32)>,
    pub deleted: bool,
    pub js_obj: ObjId,
}

impl GlTexture {
    pub(crate) fn is_defined(&self, level: u32, face: u32) -> bool {
        level < 32 && self.defined.get(face as usize).is_some_and(|m| m & (1 << level) != 0)
    }

    pub(crate) fn define(&mut self, level: u32, face: u32) {
        if let (true, Some(m)) = (level < 32, self.defined.get_mut(face as usize)) { *m |= 1 << level; }
    }

    /// Every level of the storage on every face (immutable storage, generated mipmaps).
    pub(crate) fn define_all(&mut self) {
        self.defined = [if self.mip_levels >= 32 { !0 } else { (1u32 << self.mip_levels) - 1 }; 6];
    }

    pub(crate) fn new(js_obj: ObjId) -> Self {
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
            sampling: Sampling::default(),
            base_level: 0,
            max_level: 1000,
            stencil_mode: false,
            defined: [0; 6],
            empty_images: HashMap::new(),
            upload_types: HashMap::new(),
            separate_images: HashMap::new(),
            uninit_ds: Vec::new(),
            deleted: false,
            js_obj,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct GlSampler {
    pub sampling: Sampling,
    pub js_obj: ObjId,
}

/// A sampler object replaces all sampling parameters of its unit's texture.
/// Image selection (base/max level and stencil mode) stays with the texture.
#[derive(Clone, Debug)]
pub(crate) struct Sampling {
    pub min_filter: u32,
    pub mag_filter: u32,
    pub wrap: [u32; 3],
    pub min_lod: f32,
    pub max_lod: f32,
    pub compare_mode: u32,
    pub compare_func: GpuCompareFunction,
    pub max_anisotropy: f32,
}

impl Default for Sampling {
    fn default() -> Self {
        Self {
            min_filter: gl::NEAREST_MIPMAP_LINEAR,
            mag_filter: gl::LINEAR,
            wrap: [gl::REPEAT; 3],
            min_lod: -1000.0,
            max_lod: 1000.0,
            compare_mode: gl::NONE,
            compare_func: GpuCompareFunction::LessEqual,
            max_anisotropy: 1.0,
        }
    }
}

impl Sampling {
    pub(crate) fn descriptor(&self) -> GpuSamplerDesc {
        let map_wrap = |w| match w {
            gl::REPEAT => GpuAddressMode::Repeat,
            gl::MIRRORED_REPEAT => GpuAddressMode::MirrorRepeat,
            _ => GpuAddressMode::ClampToEdge,
        };
        // A non-mipmapped min filter reads the base level only. Clamp below 0.5
        // to keep the nearest mip at the base while preserving minification.
        let (min_lod, max_lod) = if matches!(self.min_filter, gl::NEAREST | gl::LINEAR) {
            (0.0, 0.25)
        } else {
            (self.min_lod, self.max_lod)
        };
        let (min_filter, mipmap_filter) = match self.min_filter {
            gl::LINEAR | gl::LINEAR_MIPMAP_NEAREST => (GpuFilterMode::Linear, GpuFilterMode::Nearest),
            gl::NEAREST_MIPMAP_LINEAR => (GpuFilterMode::Nearest, GpuFilterMode::Linear),
            gl::LINEAR_MIPMAP_LINEAR => (GpuFilterMode::Linear, GpuFilterMode::Linear),
            _ => (GpuFilterMode::Nearest, GpuFilterMode::Nearest),
        };
        let [address_mode_u, address_mode_v, address_mode_w] = self.wrap.map(map_wrap);
        GpuSamplerDesc {
            address_mode_u, address_mode_v, address_mode_w,
            mag_filter: if self.mag_filter == gl::LINEAR { GpuFilterMode::Linear } else { GpuFilterMode::Nearest },
            min_filter,
            mipmap_filter,
            lod_min_clamp: min_lod.max(0.0),
            lod_max_clamp: max_lod.max(min_lod.max(0.0)),
            compare: (self.compare_mode == gl::COMPARE_REF_TO_TEXTURE).then_some(self.compare_func),
            max_anisotropy: self.max_anisotropy.clamp(1.0, 16.0) as u16,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct GlRenderbuffer {
    pub gpu_id: Option<GpuTextureId>,
    pub gl_internal_format: u32,
    pub format: GpuTextureFormat,
    pub width: u32,
    pub height: u32,
    /// GL sample count. Ordinary storage (0) and one-sample multisample
    /// storage (1) both need one physical sample but have different blit rules.
    pub samples: u32,
    pub ever_bound: bool,
    pub needs_init: bool,
    pub deleted: bool,
    pub js_obj: ObjId,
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
    pub ever_bound: bool,
    pub deleted: bool,
    pub js_obj: ObjId,
}

impl GlFramebuffer {
    pub(crate) fn attachments(&self) -> impl Iterator<Item = FboAttachment> + '_ {
        self.color.iter().chain([&self.depth, &self.stencil, &self.depth_stencil]).flatten().copied()
    }

    pub(crate) fn new(js_obj: ObjId) -> Self {
        Self {
            color: [None; MAX_COLOR_ATTACHMENTS],
            depth: None,
            stencil: None,
            depth_stencil: None,
            draw_buffers: std::array::from_fn(|i| if i == 0 { gl::COLOR_ATTACHMENT0 } else { gl::NONE }),
            read_buffer: gl::COLOR_ATTACHMENT0,
            ever_bound: false,
            deleted: false,
            js_obj,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct GlShader {
    pub shader_type: u32,
    pub source: String,
    pub compiled_source: String,
    pub compiled_exts: u32,
    pub compile_status: bool,
    pub info_log: String,
    /// A compile whose outcome `compile_status` and `info_log` do not hold yet.
    pub pending: Option<GpuCompileId>,
    pub deleted: bool,
    pub js_obj: ObjId,
}

/// A link whose outcome its program does not hold yet.
#[derive(Clone, Debug)]
pub(crate) struct PendingLink {
    pub compile: GpuCompileId,
    pub stages: LinkStages,
}

/// What a link needs of the vertex shader after the program is compiled.
#[derive(Clone, Debug)]
pub(crate) struct LinkStages {
    /// Set when the program captures varyings.
    pub capture_source: Option<String>,
    pub vertex_exts: u32,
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
    pub link_status: bool,
    pub validate_status: bool,
    pub info_log: String,
    pub pending: Option<PendingLink>,
    pub gpu_shader: Option<GpuShaderId>,
    pub reflection: WebGlProgramReflection,
    pub default_uniform_data: Vec<u8>,
    pub sampler_slots: HashMap<u32, crate::texture_sampling::SamplerSlot>,
    pub ubo_bindings: HashMap<u32, u32>,
    pub transform_feedback_varyings: Vec<String>,
    pub linked_tf_varyings: Vec<(String, makepad_web_types::GpuShaderVarType, u32)>,
    pub capture_outputs: Vec<std::sync::Arc<crate::feedback_capture::CaptureOutput>>,
    pub linked_tf_mode: u32,
    pub transform_feedback_mode: u32,
    pub deleted: bool,
    pub js_obj: ObjId,
}

impl GlProgram {
    pub(crate) fn new(js_obj: ObjId) -> Self {
        Self {
            vert_shader: None,
            frag_shader: None,
            explicit_attrib_locations: HashMap::new(),
            link_gen: 0,
            link_status: false,
            validate_status: false,
            info_log: String::new(),
            pending: None,
            gpu_shader: None,
            reflection: WebGlProgramReflection::default(),
            default_uniform_data: Vec::new(),
            sampler_slots: HashMap::new(),
            ubo_bindings: HashMap::new(),
            transform_feedback_varyings: Vec::new(),
            linked_tf_varyings: Vec::new(),
            capture_outputs: Vec::new(),
            linked_tf_mode: gl::INTERLEAVED_ATTRIBS,
            transform_feedback_mode: gl::INTERLEAVED_ATTRIBS,
            deleted: false,
            js_obj,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct GlSync {
    pub fence_id: u64,
    pub gpu_signaled: bool,
    pub condition: u32,
    pub flags: u32,
    pub created_turn: u64,
    pub deleted: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct GlQuery {
    pub target: Option<u32>,
    pub active: bool,
    pub deleted: bool,
    pub ended_turn: Option<u64>,
    pub occ_slots: Vec<(GpuBufferId, u32)>,
    pub result: Option<u32>,
    pub js_obj: Option<ObjId>,
}

pub(crate) const MAX_TF_BINDINGS: usize = 4;

#[derive(Clone, Debug, Default)]
pub(crate) struct GlTransformFeedback {
    pub program: Option<u64>,
    pub primitive: u32,
    pub vertices_written: u64,
    pub bindings: [IndexedBufferBinding; MAX_TF_BINDINGS],
    pub ever_bound: bool,
    pub paused: bool,
    pub js_obj: Option<ObjId>,
}

impl GlTransformFeedback {
    pub(crate) fn capturing(&self) -> bool {
        self.program.is_some() && !self.paused
    }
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
    /// `unpackColorSpace`: pictures unpack to display-p3 values.
    pub unpack_display_p3: bool,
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

impl PixelStoreState {
    /// Numeric pixelStorei targets are queried with the same version checks.
    pub(crate) fn numeric(&mut self, pname: u32, webgl2: bool) -> Option<&mut u32> {
        Some(match pname {
            gl::UNPACK_ALIGNMENT => &mut self.unpack_alignment,
            gl::PACK_ALIGNMENT => &mut self.pack_alignment,
            gl::UNPACK_COLORSPACE_CONVERSION_WEBGL => &mut self.unpack_colorspace_conversion,
            gl::UNPACK_ROW_LENGTH if webgl2 => &mut self.unpack_row_length,
            gl::UNPACK_IMAGE_HEIGHT if webgl2 => &mut self.unpack_image_height,
            gl::UNPACK_SKIP_PIXELS if webgl2 => &mut self.unpack_skip_pixels,
            gl::UNPACK_SKIP_ROWS if webgl2 => &mut self.unpack_skip_rows,
            gl::UNPACK_SKIP_IMAGES if webgl2 => &mut self.unpack_skip_images,
            gl::PACK_ROW_LENGTH if webgl2 => &mut self.pack_row_length,
            gl::PACK_SKIP_PIXELS if webgl2 => &mut self.pack_skip_pixels,
            gl::PACK_SKIP_ROWS if webgl2 => &mut self.pack_skip_rows,
            _ => return None,
        })
    }
}

impl Default for PixelStoreState {
    fn default() -> Self {
        Self {
            unpack_flip_y: false,
            unpack_premultiply_alpha: false,
            unpack_colorspace_conversion: gl::BROWSER_DEFAULT_WEBGL,
            unpack_display_p3: false,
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
    pub ops: GpuStencilFaceState,
    pub ref_val: i32,
    pub value_mask: u32,
    pub write_mask: u32,
}

impl Default for StencilFaceGl {
    fn default() -> Self {
        Self {
            ops: GpuStencilFaceState::default(),
            ref_val: 0,
            value_mask: 0xFFFF_FFFF,
            write_mask: 0xFFFF_FFFF,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct DrawBufferState {
    pub blend: bool,
    pub factors: [u32; 4],
    pub equations: [GpuBlendOperation; 2],
    pub mask: [bool; 4],
}

impl Default for DrawBufferState {
    fn default() -> Self {
        Self { blend: false, factors: [gl::ONE, gl::ZERO, gl::ONE, gl::ZERO],
            equations: [GpuBlendOperation::Add; 2], mask: [true; 4] }
    }
}

impl DrawBufferState {
    pub(crate) fn uses_constant_alpha(&self) -> bool {
        self.factors[..2].iter().any(|f| matches!(*f, gl::CONSTANT_ALPHA | gl::ONE_MINUS_CONSTANT_ALPHA))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PipelineCacheKey {
    pub shader: GpuShaderId,
    pub topology: GpuPrimitiveTopology,
    pub strip_index_format: Option<GpuIndexFormat>,
    pub front_face_cw: bool,
    pub cull_mode: GpuCullMode,
    pub depth_write: bool,
    pub depth_func: GpuCompareFunction,
    pub depth_bias_factor_bits: u32,
    pub depth_bias: i32,
    pub depth_bias_clamp_bits: u32,
    pub depth_clamp: bool,
    pub stencil_front: GpuStencilFaceState,
    pub stencil_back: GpuStencilFaceState,
    pub stencil_read_mask: u32,
    pub stencil_write_mask: u32,
    pub color_targets: [Option<GpuColorTargetState>; MAX_COLOR_ATTACHMENTS],
    pub depth_stencil_format: Option<GpuTextureFormat>,
    pub sample_count: u32,
    pub sample_mask: u32,
    pub alpha_to_coverage: bool,
    pub depth_slots: u32,
    pub attrib_layout_hash: u64,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PendingRenderPass {
    pub fbo_id: Option<u64>,
    /// The first-use clears this pass owes, independent of explicit clear values.
    pub init_colors: [bool; MAX_COLOR_ATTACHMENTS],
    pub init_depth_stencil: bool,
    pub color_rgb_no_alpha: [bool; MAX_COLOR_ATTACHMENTS],
    pub color_attachments: Vec<GpuColorAttachment>,
    pub depth_stencil_attachment: Option<GpuDepthStencilAttachment>,
    pub commands: Vec<GpuRenderPassCmd>,
    /// The resources the recorded commands read, gathered lazily (`reads_texture`/`reads_buffer`).
    pub reads: PassReads,
    /// The vertex stream slots a draw of the pass bound a buffer to. The backend keeps a slot's
    /// buffer for the rest of the pass and prefers it over a constant attribute.
    pub bound_vb_slots: u32,
    /// Active WebGL occlusion query currently counting in this pending pass.
    pub active_occ_query: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PassReads {
    scanned: usize,
    textures: HashSet<GpuTextureId>,
    buffers: HashSet<GpuBufferId>,
}

impl PendingRenderPass {
    /// Records what the commands since the last query read; each command is scanned once.
    fn scan(&mut self) {
        let Self { commands, reads, .. } = self;
        for cmd in &commands[reads.scanned..] {
            match cmd {
                GpuRenderPassCmd::SetBindings(bindings) => for b in bindings {
                    match b {
                        GpuResourceBinding::Texture { texture, .. } => { reads.textures.insert(*texture); }
                        GpuResourceBinding::UniformBuffer { buffer, .. } | GpuResourceBinding::StorageBuffer { buffer, .. } => {
                            reads.buffers.insert(*buffer);
                        }
                        _ => {}
                    }
                },
                GpuRenderPassCmd::SetVertexBuffer { buffer, .. } | GpuRenderPassCmd::SetIndexBuffer { buffer, .. } => {
                    reads.buffers.insert(*buffer);
                }
                GpuRenderPassCmd::DrawIndirect { indirect_buffer, .. } | GpuRenderPassCmd::DrawIndexedIndirect { indirect_buffer, .. } => {
                    reads.buffers.insert(*indirect_buffer);
                }
                _ => {}
            }
        }
        reads.scanned = commands.len();
    }

    pub(crate) fn attaches_texture(&self, id: GpuTextureId) -> bool {
        let is_target = |target| matches!(target, GpuRenderTarget::Texture { texture, .. } if texture == id);
        self.color_attachments.iter().any(|a| is_target(a.target))
            || self.depth_stencil_attachment.is_some_and(|a| is_target(a.target))
    }

    /// Whether the pass renders to or samples `texture`: a write to it must wait for the pass.
    pub(crate) fn uses_texture(&mut self, texture: GpuTextureId) -> bool {
        if self.attaches_texture(texture) { return true; }
        self.scan();
        self.reads.textures.contains(&texture)
    }

    /// Whether the pass reads `buffer`: a write to it must wait for the pass.
    pub(crate) fn uses_buffer(&mut self, buffer: GpuBufferId) -> bool {
        self.scan();
        self.reads.buffers.contains(&buffer)
    }
}
