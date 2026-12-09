//! Full WebGL 1 & WebGL 2 GL state machine, context lifecycle, and binding lookups.

use std::collections::{HashMap, HashSet, VecDeque};

use makepad_js::{JsValue, ObjId};
use makepad_web_types::{
    CanvasSurfaceDesc, GpuBackend, GpuBufferId, GpuDevice, GpuError, GpuLimits,
    GpuRenderPipelineId, GpuSurfaceId, GpuTextureFormat, Web3dApi,
};

use crate::constants as gl;
pub(crate) use crate::resources::{
    FboAttachment, GlBuffer, GlFramebuffer, GlProgram, GlQuery, GlRenderbuffer, GlSampler,
    GlShader, GlSync, GlTexture, GlTransformFeedback, GlVao, IndexedBufferBinding,
    PendingRenderPass, PipelineCacheKey, PixelStoreState, StencilFaceGl, TextureUnitBindings,
    UniformLocMeta, VertexAttribState, MAX_COLOR_ATTACHMENTS, MAX_TEXTURE_UNITS, MAX_UBO_BINDINGS,
    MAX_VERTEX_ATTRIBS, UBO_OFFSET_ALIGNMENT,
};
use crate::{WebGlContextEventNotice, WebGlContextId, WebGlContextOptions};

pub(crate) struct WebGlContext {
    pub id: WebGlContextId,
    pub is_webgl2: bool,
    pub options: WebGlContextOptions,
    pub canvas_obj: JsValue,
    pub js_obj: ObjId,
    pub drawing_buffer_width: u32,
    pub drawing_buffer_height: u32,
    pub drawing_buffer_color_space: String,
    pub origin_clean: bool,
    pub context_lost: bool,
    pub lost_by_extension: bool,
    pub lost_error_emitted: bool,
    pub lost_reason: Option<String>,
    pub dirty: bool,

    pub device: Box<dyn GpuDevice>,
    pub surface_id: GpuSurfaceId,
    pub limits: GpuLimits,
    pub strings: crate::WebGlStrings,

    pub errors: VecDeque<u32>,
    pub next_res_id: u64,
    pub next_fence_id: u64,

    pub buffers: HashMap<u64, GlBuffer>,
    pub vaos: HashMap<u64, GlVao>,
    pub textures: HashMap<u64, GlTexture>,
    pub samplers: HashMap<u64, GlSampler>,
    pub renderbuffers: HashMap<u64, GlRenderbuffer>,
    pub framebuffers: HashMap<u64, GlFramebuffer>,
    pub shaders: HashMap<u64, GlShader>,
    pub programs: HashMap<u64, GlProgram>,
    pub uniform_locations: HashMap<u64, UniformLocMeta>,
    pub syncs: HashMap<u64, GlSync>,
    pub queries: HashMap<u64, GlQuery>,
    pub transform_feedbacks: HashMap<u64, GlTransformFeedback>,

    // Bindings
    pub current_vao: u64,
    pub array_buffer: Option<u64>,
    pub uniform_buffer: Option<u64>,
    pub copy_read_buffer: Option<u64>,
    pub copy_write_buffer: Option<u64>,
    pub pixel_pack_buffer: Option<u64>,
    pub pixel_unpack_buffer: Option<u64>,
    pub transform_feedback_buffer: Option<u64>,
    pub indexed_uniform_buffers: [IndexedBufferBinding; MAX_UBO_BINDINGS],
    pub indexed_tf_buffers: [IndexedBufferBinding; MAX_UBO_BINDINGS],
    pub active_texture_unit: usize,
    pub texture_units: [TextureUnitBindings; MAX_TEXTURE_UNITS],
    pub bound_samplers: [Option<u64>; MAX_TEXTURE_UNITS],
    pub draw_framebuffer: Option<u64>,
    pub read_framebuffer: Option<u64>,
    pub renderbuffer: Option<u64>,
    pub current_program: Option<u64>,
    pub bound_transform_feedback: Option<u64>,
    pub active_queries: HashMap<u32, u64>,
    pub generic_attribs: [[f32; 4]; MAX_VERTEX_ATTRIBS],

    // Capabilities & raster state
    pub blend: bool,
    pub cull_face: bool,
    pub depth_test: bool,
    pub dither: bool,
    pub polygon_offset_fill: bool,
    pub sample_alpha_to_coverage: bool,
    pub sample_coverage: bool,
    pub scissor_test: bool,
    pub stencil_test: bool,
    pub rasterizer_discard: bool,

    pub blend_src_rgb: u32,
    pub blend_dst_rgb: u32,
    pub blend_src_alpha: u32,
    pub blend_dst_alpha: u32,
    pub blend_eq_rgb: u32,
    pub blend_eq_alpha: u32,
    pub blend_color: [f32; 4],

    pub clear_color: [f32; 4],
    pub clear_depth: f32,
    pub clear_stencil: i32,
    pub color_mask: [bool; 4],
    pub depth_mask: bool,
    pub depth_func: u32,
    pub depth_range: [f32; 2],

    pub stencil_front: StencilFaceGl,
    pub stencil_back: StencilFaceGl,

    pub cull_face_mode: u32,
    pub front_face: u32,
    pub polygon_offset_factor: f32,
    pub polygon_offset_units: f32,
    pub line_width: f32,
    pub sample_coverage_value: f32,
    pub sample_coverage_invert: bool,
    pub generate_mipmap_hint: u32,
    pub fragment_derivative_hint: u32,

    pub viewport: [i32; 4],
    pub scissor_box: [i32; 4],
    pub pixel_store: PixelStoreState,

    pub enabled_extensions: HashSet<&'static str>,
    pub extension_objs: HashMap<&'static str, ObjId>,

    pub pipeline_cache: HashMap<PipelineCacheKey, GpuRenderPipelineId>,
    pub pending_pass: Option<PendingRenderPass>,
    pub emulated_index_buf: Option<(GpuBufferId, u64)>,
    pub emulated_index_cursor: u64,
}

impl WebGlContext {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        id: WebGlContextId,
        is_webgl2: bool,
        options: WebGlContextOptions,
        canvas_obj: JsValue,
        js_obj: ObjId,
        width: u32,
        height: u32,
        mut device: Box<dyn GpuDevice>,
        strings: crate::WebGlStrings,
    ) -> Result<Self, GpuError> {
        let limits = device.limits();
        let w = width.max(1).min(limits.max_texture_dim_2d);
        let h = height.max(1).min(limits.max_texture_dim_2d);
        let surface_id = device.create_canvas_surface(CanvasSurfaceDesc {
            width: w,
            height: h,
            format: GpuTextureFormat::Bgra8Unorm,
            alpha: options.alpha,
            depth: options.depth,
            stencil: options.stencil,
            antialias: options.antialias,
            premultiplied_alpha: options.premultiplied_alpha,
            preserve_drawing_buffer: options.preserve_drawing_buffer,
        })?;
        let mut vaos = HashMap::new();
        vaos.insert(0, GlVao::default());
        Ok(Self {
            id,
            is_webgl2,
            options,
            canvas_obj,
            js_obj,
            drawing_buffer_width: width,
            drawing_buffer_height: height,
            drawing_buffer_color_space: "srgb".to_string(),
            origin_clean: true,
            context_lost: false,
            lost_by_extension: false,
            lost_error_emitted: false,
            lost_reason: None,
            dirty: false,
            device,
            surface_id,
            limits,
            strings,
            errors: VecDeque::new(),
            next_res_id: 1,
            next_fence_id: 1,
            buffers: HashMap::new(),
            vaos,
            textures: HashMap::new(),
            samplers: HashMap::new(),
            renderbuffers: HashMap::new(),
            framebuffers: HashMap::new(),
            shaders: HashMap::new(),
            programs: HashMap::new(),
            uniform_locations: HashMap::new(),
            syncs: HashMap::new(),
            queries: HashMap::new(),
            transform_feedbacks: HashMap::new(),
            current_vao: 0,
            array_buffer: None,
            uniform_buffer: None,
            copy_read_buffer: None,
            copy_write_buffer: None,
            pixel_pack_buffer: None,
            pixel_unpack_buffer: None,
            transform_feedback_buffer: None,
            indexed_uniform_buffers: [IndexedBufferBinding::default(); MAX_UBO_BINDINGS],
            indexed_tf_buffers: [IndexedBufferBinding::default(); MAX_UBO_BINDINGS],
            active_texture_unit: 0,
            texture_units: [TextureUnitBindings::default(); MAX_TEXTURE_UNITS],
            bound_samplers: [None; MAX_TEXTURE_UNITS],
            draw_framebuffer: None,
            read_framebuffer: None,
            renderbuffer: None,
            current_program: None,
            bound_transform_feedback: None,
            active_queries: HashMap::new(),
            generic_attribs: [[0.0, 0.0, 0.0, 1.0]; MAX_VERTEX_ATTRIBS],
            blend: false,
            cull_face: false,
            depth_test: false,
            dither: true,
            polygon_offset_fill: false,
            sample_alpha_to_coverage: false,
            sample_coverage: false,
            scissor_test: false,
            stencil_test: false,
            rasterizer_discard: false,
            blend_src_rgb: gl::ONE,
            blend_dst_rgb: gl::ZERO,
            blend_src_alpha: gl::ONE,
            blend_dst_alpha: gl::ZERO,
            blend_eq_rgb: gl::FUNC_ADD,
            blend_eq_alpha: gl::FUNC_ADD,
            blend_color: [0.0; 4],
            clear_color: [0.0; 4],
            clear_depth: 1.0,
            clear_stencil: 0,
            color_mask: [true; 4],
            depth_mask: true,
            depth_func: gl::LESS,
            depth_range: [0.0, 1.0],
            stencil_front: StencilFaceGl::default(),
            stencil_back: StencilFaceGl::default(),
            cull_face_mode: gl::BACK,
            front_face: gl::CCW,
            polygon_offset_factor: 0.0,
            polygon_offset_units: 0.0,
            line_width: 1.0,
            sample_coverage_value: 1.0,
            sample_coverage_invert: false,
            generate_mipmap_hint: gl::DONT_CARE,
            fragment_derivative_hint: gl::DONT_CARE,
            viewport: [0, 0, width as i32, height as i32],
            scissor_box: [0, 0, width as i32, height as i32],
            pixel_store: PixelStoreState::default(),
            enabled_extensions: HashSet::new(),
            extension_objs: HashMap::new(),
            pipeline_cache: HashMap::new(),
            pending_pass: None,
            emulated_index_buf: None,
            emulated_index_cursor: 0,
        })
    }

    pub(crate) fn alloc_res_id(&mut self) -> u64 {
        let id = self.next_res_id;
        self.next_res_id += 1;
        id
    }

    pub(crate) fn record_error(&mut self, code: u32) {
        if code == gl::NO_ERROR || self.context_lost {
            return;
        }
        if !self.errors.contains(&code) && self.errors.len() < 64 {
            self.errors.push_back(code);
        }
    }

    pub(crate) fn record_gpu_error(&mut self, err: GpuError) {
        match err {
            GpuError::ContextLost(reason) => {
                self.mark_lost(&reason, false);
            }
            GpuError::OutOfMemory(_) | GpuError::QuotaExceeded(_) => self.record_error(gl::OUT_OF_MEMORY),
            GpuError::Validation(_) | GpuError::ShaderCompile(_) | GpuError::Unsupported(_) => {
                self.record_error(gl::INVALID_OPERATION);
            }
        }
    }

    pub(crate) fn pop_error(&mut self) -> u32 {
        self.sync_device_lost();
        if self.context_lost {
            if !self.lost_error_emitted {
                self.lost_error_emitted = true;
                return gl::CONTEXT_LOST_WEBGL;
            }
            return gl::NO_ERROR;
        }
        self.errors.pop_front().unwrap_or(gl::NO_ERROR)
    }

    pub(crate) fn sync_device_lost(&mut self) -> Option<WebGlContextEventNotice> {
        if !self.context_lost {
            if let Some(reason) = self.device.is_lost().map(str::to_owned) {
                return self.mark_lost(&reason, false);
            }
        }
        None
    }

    pub(crate) fn is_lost(&mut self) -> bool {
        self.sync_device_lost();
        self.context_lost
    }

    pub(crate) fn mark_lost(&mut self, reason: &str, by_ext: bool) -> Option<WebGlContextEventNotice> {
        if self.context_lost {
            return None;
        }
        self.context_lost = true;
        self.lost_by_extension = by_ext;
        self.lost_error_emitted = false;
        self.lost_reason = Some(reason.to_string());
        self.pending_pass = None;
        self.errors.clear();
        self.device.lose_context(reason);
        Some(WebGlContextEventNotice::ContextLost {
            ctx_id: self.id,
            canvas_obj: self.canvas_obj,
            reason: reason.to_string(),
        })
    }

    pub(crate) fn restore(
        &mut self,
        backend: &dyn GpuBackend,
        origin: &str,
    ) -> Result<Option<WebGlContextEventNotice>, GpuError> {
        if !self.context_lost {
            return Ok(None);
        }
        let api = if self.is_webgl2 { Web3dApi::WebGl2 } else { Web3dApi::WebGl1 };
        let mut device = backend.create_device(origin, api)?;
        let limits = device.limits();
        let w = self.drawing_buffer_width.max(1).min(limits.max_texture_dim_2d);
        let h = self.drawing_buffer_height.max(1).min(limits.max_texture_dim_2d);
        let surface_id = device.create_canvas_surface(CanvasSurfaceDesc {
            width: w,
            height: h,
            format: GpuTextureFormat::Bgra8Unorm,
            alpha: self.options.alpha,
            depth: self.options.depth,
            stencil: self.options.stencil,
            antialias: self.options.antialias,
            premultiplied_alpha: self.options.premultiplied_alpha,
            preserve_drawing_buffer: self.options.preserve_drawing_buffer,
        })?;
        self.device = device;
        self.surface_id = surface_id;
        self.limits = limits;
        self.reset_state_after_restore();
        Ok(Some(WebGlContextEventNotice::ContextRestored {
            ctx_id: self.id,
            canvas_obj: self.canvas_obj,
        }))
    }

    fn reset_state_after_restore(&mut self) {
        self.context_lost = false;
        self.lost_by_extension = false;
        self.lost_error_emitted = false;
        self.lost_reason = None;
        self.dirty = false;
        self.errors.clear();
        self.buffers.clear();
        self.vaos.clear();
        self.vaos.insert(0, GlVao::default());
        self.textures.clear();
        self.samplers.clear();
        self.renderbuffers.clear();
        self.framebuffers.clear();
        self.shaders.clear();
        self.programs.clear();
        self.uniform_locations.clear();
        self.syncs.clear();
        self.queries.clear();
        self.transform_feedbacks.clear();
        self.pipeline_cache.clear();
        self.pending_pass = None;
        self.emulated_index_buf = None;
        self.emulated_index_cursor = 0;
        self.current_vao = 0;
        self.array_buffer = None;
        self.uniform_buffer = None;
        self.copy_read_buffer = None;
        self.copy_write_buffer = None;
        self.pixel_pack_buffer = None;
        self.pixel_unpack_buffer = None;
        self.transform_feedback_buffer = None;
        self.indexed_uniform_buffers = [IndexedBufferBinding::default(); MAX_UBO_BINDINGS];
        self.indexed_tf_buffers = [IndexedBufferBinding::default(); MAX_UBO_BINDINGS];
        self.active_texture_unit = 0;
        self.texture_units = [TextureUnitBindings::default(); MAX_TEXTURE_UNITS];
        self.bound_samplers = [None; MAX_TEXTURE_UNITS];
        self.draw_framebuffer = None;
        self.read_framebuffer = None;
        self.renderbuffer = None;
        self.current_program = None;
        self.bound_transform_feedback = None;
        self.active_queries.clear();
        self.generic_attribs = [[0.0, 0.0, 0.0, 1.0]; MAX_VERTEX_ATTRIBS];
        self.blend = false;
        self.cull_face = false;
        self.depth_test = false;
        self.dither = true;
        self.polygon_offset_fill = false;
        self.sample_alpha_to_coverage = false;
        self.sample_coverage = false;
        self.scissor_test = false;
        self.stencil_test = false;
        self.rasterizer_discard = false;
        self.blend_src_rgb = gl::ONE;
        self.blend_dst_rgb = gl::ZERO;
        self.blend_src_alpha = gl::ONE;
        self.blend_dst_alpha = gl::ZERO;
        self.blend_eq_rgb = gl::FUNC_ADD;
        self.blend_eq_alpha = gl::FUNC_ADD;
        self.blend_color = [0.0; 4];
        self.clear_color = [0.0; 4];
        self.clear_depth = 1.0;
        self.clear_stencil = 0;
        self.color_mask = [true; 4];
        self.depth_mask = true;
        self.depth_func = gl::LESS;
        self.depth_range = [0.0, 1.0];
        self.stencil_front = StencilFaceGl::default();
        self.stencil_back = StencilFaceGl::default();
        self.cull_face_mode = gl::BACK;
        self.front_face = gl::CCW;
        self.polygon_offset_factor = 0.0;
        self.polygon_offset_units = 0.0;
        self.line_width = 1.0;
        self.sample_coverage_value = 1.0;
        self.sample_coverage_invert = false;
        self.generate_mipmap_hint = gl::DONT_CARE;
        self.fragment_derivative_hint = gl::DONT_CARE;
        self.viewport = [0, 0, self.drawing_buffer_width as i32, self.drawing_buffer_height as i32];
        self.scissor_box = [0, 0, self.drawing_buffer_width as i32, self.drawing_buffer_height as i32];
        self.pixel_store = PixelStoreState::default();
        self.enabled_extensions.clear();
    }

    pub(crate) fn current_vao(&self) -> &GlVao {
        self.vaos.get(&self.current_vao).unwrap_or_else(|| &self.vaos[&0])
    }

    pub(crate) fn current_vao_mut(&mut self) -> &mut GlVao {
        let id = self.current_vao;
        self.vaos.entry(id).or_default()
    }

    pub(crate) fn bound_buffer_for_target(&self, target: u32) -> Result<Option<u64>, u32> {
        match target {
            gl::ARRAY_BUFFER => Ok(self.array_buffer),
            gl::ELEMENT_ARRAY_BUFFER => Ok(self.current_vao().element_array_buffer),
            gl::UNIFORM_BUFFER if self.is_webgl2 => Ok(self.uniform_buffer),
            gl::COPY_READ_BUFFER if self.is_webgl2 => Ok(self.copy_read_buffer),
            gl::COPY_WRITE_BUFFER if self.is_webgl2 => Ok(self.copy_write_buffer),
            gl::PIXEL_PACK_BUFFER if self.is_webgl2 => Ok(self.pixel_pack_buffer),
            gl::PIXEL_UNPACK_BUFFER if self.is_webgl2 => Ok(self.pixel_unpack_buffer),
            gl::TRANSFORM_FEEDBACK_BUFFER if self.is_webgl2 => Ok(self.transform_feedback_buffer),
            _ => Err(gl::INVALID_ENUM),
        }
    }

    pub(crate) fn bound_texture_for_target(&self, target: u32) -> Result<Option<u64>, u32> {
        let u = &self.texture_units[self.active_texture_unit];
        match target {
            gl::TEXTURE_2D => Ok(u.tex_2d),
            gl::TEXTURE_CUBE_MAP
            | gl::TEXTURE_CUBE_MAP_POSITIVE_X
            | gl::TEXTURE_CUBE_MAP_NEGATIVE_X
            | gl::TEXTURE_CUBE_MAP_POSITIVE_Y
            | gl::TEXTURE_CUBE_MAP_NEGATIVE_Y
            | gl::TEXTURE_CUBE_MAP_POSITIVE_Z
            | gl::TEXTURE_CUBE_MAP_NEGATIVE_Z => Ok(u.tex_cube),
            gl::TEXTURE_3D if self.is_webgl2 => Ok(u.tex_3d),
            gl::TEXTURE_2D_ARRAY if self.is_webgl2 => Ok(u.tex_2d_array),
            _ => Err(gl::INVALID_ENUM),
        }
    }

    pub(crate) fn resize(&mut self, width: u32, height: u32) {
        if self.is_lost() {
            return;
        }
        self.flush_pending_pass();
        self.drawing_buffer_width = width;
        self.drawing_buffer_height = height;
        let w = width.max(1).min(self.limits.max_texture_dim_2d);
        let h = height.max(1).min(self.limits.max_texture_dim_2d);
        if let Err(e) = self.device.resize_canvas_surface(self.surface_id, w, h) {
            self.record_gpu_error(e);
        }
    }
}
