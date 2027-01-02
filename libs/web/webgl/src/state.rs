//! Full WebGL 1 & WebGL 2 GL state machine, context lifecycle, and binding lookups.

use std::collections::{HashMap, HashSet, VecDeque};

use makepad_js::{JsValue, ObjId};
use makepad_web_types::{
    CanvasSurfaceDesc, GpuBackend, GpuBufferId, GpuCompareFunction, GpuDevice, GpuError, GpuLimits,
    GpuRenderPipelineId, GpuResourceBinding, GpuSurfaceId, GpuTextureFormat, HandleSlab, Web3dApi,
};

use crate::constants as gl;
use crate::scalar::ScalarKind;
pub(crate) use crate::resources::{
    FboAttachment, GlBuffer, GlFramebuffer, GlProgram, GlQuery, GlRenderbuffer, GlSampler,
    GlShader, GlSync, GlTexture, GlTransformFeedback, GlVao, IndexedBufferBinding,
    PendingRenderPass, PipelineCacheKey, PixelStoreState, StencilFaceGl, TextureUnitBindings,
    UniformLocMeta, VertexAttribState, MAX_COLOR_ATTACHMENTS, MAX_TEXTURE_UNITS, MAX_UBO_BINDINGS,
    MAX_VERTEX_ATTRIBS, UBO_OFFSET_ALIGNMENT,
};
use crate::{ResKind, WebGlContextEventNotice, WebGlContextId, WebGlContextOptions};

/// An object made on a lost context: it has no state, before or after a restore.
pub(crate) const INERT_HANDLE: u64 = HandleSlab::<()>::INERT;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestoreState { AwaitingEvent, Denied, Allowed, Requested }

pub(crate) struct WebGlContext {
    pub id: WebGlContextId,
    pub is_webgl2: bool,
    pub options: WebGlContextOptions,
    pub canvas_obj: JsValue,
    pub js_obj: ObjId,
    pub drawing_buffer_width: u32,
    pub drawing_buffer_height: u32,
    pub drawing_buffer_display_p3: bool,
    pub origin_clean: bool,
    pub context_lost: bool,
    pub restore_state: RestoreState,
    pub lost_by_extension: bool,
    pub lost_error_emitted: bool,
    pub lost_reason: Option<String>,
    /// Why GPU work failed, each distinct reason once, for the page's console.
    pub gpu_diagnostics: Vec<String>,
    gpu_errors_seen: HashSet<String>,
    pub dirty: bool,

    pub device: Box<dyn GpuDevice>,
    pub surface_id: GpuSurfaceId,
    pub limits: GpuLimits,
    pub strings: crate::WebGlStrings,

    pub errors: VecDeque<u32>,
    pub next_fence_id: u64,

    pub buffers: HandleSlab<GlBuffer>,
    /// The vertex array bound when no object is (`current_vao` 0).
    pub default_vao: GlVao,
    pub vaos: HandleSlab<GlVao>,
    pub textures: HandleSlab<GlTexture>,
    pub samplers: HandleSlab<GlSampler>,
    pub renderbuffers: HandleSlab<GlRenderbuffer>,
    pub framebuffers: HandleSlab<GlFramebuffer>,
    pub shaders: HandleSlab<GlShader>,
    pub programs: HandleSlab<GlProgram>,
    pub uniform_locations: HandleSlab<UniformLocMeta>,
    pub syncs: HandleSlab<GlSync>,
    pub queries: HandleSlab<GlQuery>,
    pub transform_feedbacks: HandleSlab<GlTransformFeedback>,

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
    pub default_tf: GlTransformFeedback,
    pub active_texture_unit: usize,
    pub incomplete_textures: crate::texture_sampling::IncompleteTextures,
    pub texture_units: [TextureUnitBindings; MAX_TEXTURE_UNITS],
    pub bound_samplers: [Option<u64>; MAX_TEXTURE_UNITS],
    pub draw_framebuffer: Option<u64>,
    pub read_framebuffer: Option<u64>,
    pub renderbuffer: Option<u64>,
    pub current_program: Option<u64>,
    pub bound_transform_feedback: Option<u64>,
    pub active_queries: HashMap<u32, u64>,
    pub generic_attribs: [[f32; 4]; MAX_VERTEX_ATTRIBS],
    pub generic_attrib_kinds: [ScalarKind; MAX_VERTEX_ATTRIBS],

    // Capabilities & raster state
    pub draw_buffers: [crate::resources::DrawBufferState; MAX_COLOR_ATTACHMENTS],
    pub cull_face: bool,
    pub depth_test: bool,
    pub dither: bool,
    pub polygon_offset_fill: bool,
    pub polygon_offset_line: bool,
    pub polygon_mode: u32,
    pub depth_clamp: bool,
    /// The enabled `CLIP_DISTANCEi_WEBGL`, one bit each.
    pub clip_planes: u32,
    pub sample_alpha_to_coverage: bool,
    pub sample_coverage: bool,
    pub scissor_test: bool,
    pub stencil_test: bool,
    pub rasterizer_discard: bool,

    pub blend_color: [f32; 4],

    pub clear_color: [f32; 4],
    pub clear_depth: f32,
    pub clear_stencil: i32,
    pub depth_mask: bool,
    pub depth_func: GpuCompareFunction,
    pub depth_range: [f32; 2],

    pub stencil_front: StencilFaceGl,
    pub stencil_back: StencilFaceGl,

    pub cull_face_mode: u32,
    pub front_face: u32,
    pub clip_origin: u32,
    pub clip_depth_mode: u32,
    pub provoking_vertex: u32,
    pub polygon_offset_factor: f32,
    pub polygon_offset_units: f32,
    pub polygon_offset_clamp: f32,
    pub line_width: f32,
    pub sample_coverage_value: f32,
    pub sample_coverage_invert: bool,
    pub generate_mipmap_hint: u32,
    pub fragment_derivative_hint: u32,

    pub viewport: [i32; 4],
    pub scissor_box: [i32; 4],
    pub pixel_store: PixelStoreState,

    pub enabled_extensions: HashSet<&'static str>,
    pub pipeline_support: HashMap<crate::pipeline_cache::PipelineProbe, bool>,
    pub extension_objs: HashMap<&'static str, ObjId>,

    /// Each pipeline state's pipeline, or `None` where the device refused that state for good:
    /// a draw in a refused state fails at once instead of asking the device again.
    pub pipeline_cache: HashMap<PipelineCacheKey, Option<GpuRenderPipelineId>>,
    pub compiling_pipelines: Vec<(PipelineCacheKey, GpuRenderPipelineId)>,
    pub pending_pass: Option<PendingRenderPass>,
    /// Submitted draw storage, in reverse order for the next pass.
    pub spare_bindings: Vec<Vec<GpuResourceBinding>>,
    pub emulated_index_buf: Option<(GpuBufferId, u64)>,
    pub emulated_index_cursor: u64,
    pub occlusion_query_buf: Option<(GpuBufferId, u32)>,
    pub retired_occ_bufs: Vec<GpuBufferId>,
    pub turn_id: u64,
    /// Program, quad and pipelines of clears drawn as a quad (`blit_clear`).
    pub clear_draw: crate::blit_clear::ClearDraw,
    /// Program, pipelines and scratch texture of drawn `blitFramebuffer`s (`blit_pass`).
    pub blit_draw: crate::blit_pass::BlitDraw,
    /// `readBuffer` of the default framebuffer: BACK or NONE.
    pub default_read_buffer: u32,
    /// `drawBuffers` slot 0 of the default framebuffer: BACK or NONE.
    pub default_draw_buffer: u32,
}

fn allocate_drawing_buffer<T>(
    width: u32, height: u32, max_dim: u32, mut allocate: impl FnMut(u32, u32) -> Result<T, GpuError>,
) -> Result<(T, u32, u32), GpuError> {
    let (mut w, mut h) = (width.clamp(1, max_dim), height.clamp(1, max_dim));
    loop {
        match allocate(w, h) {
            Ok(value) => {
                if w < width || h < height {
                    eprintln!("WebGL drawing buffer reduced from {width}x{height} to {w}x{h}");
                }
                return Ok((value, w, h));
            }
            Err(GpuError::QuotaExceeded(_) | GpuError::OutOfMemory(_)) if w > 1 || h > 1 => {
                w = w.div_ceil(2);
                h = h.div_ceil(2);
            }
            Err(e) => return Err(e),
        }
    }
}

fn create_drawing_buffer(device: &mut dyn GpuDevice, options: &mut WebGlContextOptions,
    width: u32, height: u32, mut reclaim: impl FnMut() -> bool) -> Result<(GpuSurfaceId, u32, u32), GpuError> {
    allocate_drawing_buffer(width, height, device.limits().max_texture_dim_2d, |w, h| {
        let mut desc = CanvasSurfaceDesc { width: w, height: h, format: GpuTextureFormat::Bgra8Unorm, alpha: options.alpha,
            depth: options.depth, stencil: options.stencil, antialias: options.antialias,
            premultiplied_alpha: options.premultiplied_alpha, preserve_drawing_buffer: options.preserve_drawing_buffer };
        loop {
            match device.create_canvas_surface(desc) {
                Err(GpuError::Unsupported(_)) if desc.antialias => desc.antialias = false,
                Err(GpuError::QuotaExceeded(_)) if reclaim() => continue,
                Ok(id) => {
                    options.antialias = desc.antialias;
                    return Ok(id);
                }
                Err(err) => return Err(err),
            }
        }
    })
}

impl WebGlContext {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        id: WebGlContextId,
        is_webgl2: bool,
        mut options: WebGlContextOptions,
        canvas_obj: JsValue,
        js_obj: ObjId,
        width: u32,
        height: u32,
        mut device: Box<dyn GpuDevice>,
        strings: crate::WebGlStrings,
        reclaim: impl FnMut() -> bool,
    ) -> Result<Self, GpuError> {
        let limits = device.limits();
        let (surface_id, width, height) = create_drawing_buffer(device.as_mut(), &mut options, width, height, reclaim)?;
        Ok(Self {
            id,
            is_webgl2,
            options,
            canvas_obj,
            js_obj,
            drawing_buffer_width: width,
            drawing_buffer_height: height,
            drawing_buffer_display_p3: false,
            origin_clean: true,
            context_lost: false,
            lost_by_extension: false,
            restore_state: RestoreState::AwaitingEvent,
            lost_error_emitted: false,
            lost_reason: None,
            gpu_diagnostics: Vec::new(),
            gpu_errors_seen: HashSet::new(),
            dirty: false,
            device,
            surface_id,
            limits,
            strings,
            errors: VecDeque::new(),
            next_fence_id: 1,
            buffers: HandleSlab::default(),
            default_vao: GlVao::default(),
            vaos: HandleSlab::default(),
            textures: HandleSlab::default(),
            samplers: HandleSlab::default(),
            renderbuffers: HandleSlab::default(),
            framebuffers: HandleSlab::default(),
            shaders: HandleSlab::default(),
            programs: HandleSlab::default(),
            uniform_locations: HandleSlab::default(),
            syncs: HandleSlab::default(),
            queries: HandleSlab::default(),
            transform_feedbacks: HandleSlab::default(),
            current_vao: 0,
            array_buffer: None,
            uniform_buffer: None,
            copy_read_buffer: None,
            copy_write_buffer: None,
            pixel_pack_buffer: None,
            pixel_unpack_buffer: None,
            transform_feedback_buffer: None,
            indexed_uniform_buffers: [IndexedBufferBinding::default(); MAX_UBO_BINDINGS],
            default_tf: GlTransformFeedback::default(),
            active_texture_unit: 0,
            incomplete_textures: Default::default(),
            texture_units: [TextureUnitBindings::default(); MAX_TEXTURE_UNITS],
            bound_samplers: [None; MAX_TEXTURE_UNITS],
            draw_framebuffer: None,
            read_framebuffer: None,
            renderbuffer: None,
            current_program: None,
            bound_transform_feedback: None,
            active_queries: HashMap::new(),
            generic_attribs: [[0.0, 0.0, 0.0, 1.0]; MAX_VERTEX_ATTRIBS],
            generic_attrib_kinds: [ScalarKind::Float; MAX_VERTEX_ATTRIBS],
            draw_buffers: Default::default(),
            cull_face: false,
            depth_test: false,
            dither: true,
            polygon_offset_fill: false,
            polygon_offset_line: false,
            polygon_mode: gl::FILL_WEBGL,
            depth_clamp: false,
            clip_planes: 0,
            sample_alpha_to_coverage: false,
            sample_coverage: false,
            scissor_test: false,
            stencil_test: false,
            rasterizer_discard: false,
            blend_color: [0.0; 4],
            clear_color: [0.0; 4],
            clear_depth: 1.0,
            clear_stencil: 0,
            depth_mask: true,
            depth_func: GpuCompareFunction::Less,
            depth_range: [0.0, 1.0],
            stencil_front: StencilFaceGl::default(),
            stencil_back: StencilFaceGl::default(),
            cull_face_mode: gl::BACK,
            front_face: gl::CCW,
            clip_origin: gl::LOWER_LEFT_EXT,
            clip_depth_mode: gl::NEGATIVE_ONE_TO_ONE_EXT,
            provoking_vertex: gl::LAST_VERTEX_CONVENTION_WEBGL,
            polygon_offset_factor: 0.0,
            polygon_offset_units: 0.0,
            polygon_offset_clamp: 0.0,
            line_width: 1.0,
            sample_coverage_value: 1.0,
            sample_coverage_invert: false,
            generate_mipmap_hint: gl::DONT_CARE,
            fragment_derivative_hint: gl::DONT_CARE,
            viewport: [0, 0, width as i32, height as i32],
            scissor_box: [0, 0, width as i32, height as i32],
            pixel_store: PixelStoreState::default(),
            enabled_extensions: HashSet::new(),
            pipeline_support: HashMap::new(),
            extension_objs: HashMap::new(),
            pipeline_cache: HashMap::new(),
            compiling_pipelines: Vec::new(),
            pending_pass: None,
            spare_bindings: Vec::new(),
            emulated_index_buf: None,
            emulated_index_cursor: 0,
            occlusion_query_buf: None,
            retired_occ_bufs: Vec::new(),
            turn_id: 0,
            clear_draw: Default::default(),
            blit_draw: Default::default(),
            default_read_buffer: gl::BACK,
            default_draw_buffer: gl::BACK,
        })
    }

    /// The handle a new object of `kind` keeps its state under. A lost context makes objects
    /// without state.
    pub(crate) fn reserve(&mut self, kind: ResKind) -> u64 {
        if self.context_lost { return INERT_HANDLE; }
        let id = match kind {
            ResKind::Buffer => self.buffers.reserve(),
            ResKind::Vao => self.vaos.reserve(),
            ResKind::Texture => self.textures.reserve(),
            ResKind::Sampler => self.samplers.reserve(),
            ResKind::Renderbuffer => self.renderbuffers.reserve(),
            ResKind::Framebuffer => self.framebuffers.reserve(),
            ResKind::Shader => self.shaders.reserve(),
            ResKind::Program => self.programs.reserve(),
            ResKind::UniformLocation => self.uniform_locations.reserve(),
            ResKind::Sync => self.syncs.reserve(),
            ResKind::Query => self.queries.reserve(),
            ResKind::TransformFeedback => self.transform_feedbacks.reserve(),
        };
        if id == INERT_HANDLE { self.record_error(gl::OUT_OF_MEMORY); }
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

    pub(crate) fn record_extension_error(&mut self, code: u32) {
        if !self.errors.contains(&code) { self.errors.push_back(code); }
    }

    pub(crate) fn record_gpu_error(&mut self, err: GpuError) {
        let code = self.map_gpu_error(err);
        self.record_error(code);
    }

    pub(crate) fn map_gpu_error(&mut self, err: GpuError) -> u32 {
        if !matches!(err, GpuError::ContextLost(_)) {
            let message = err.to_string();
            if self.gpu_errors_seen.insert(message.clone()) {
                self.gpu_diagnostics.push(message);
            }
        }
        match err {
            GpuError::ContextLost(reason) => {
                self.mark_lost(&reason, false);
                gl::CONTEXT_LOST_WEBGL
            }
            GpuError::OutOfMemory(_) | GpuError::QuotaExceeded(_) => gl::OUT_OF_MEMORY,
            GpuError::Validation(_) | GpuError::ShaderCompile(_) | GpuError::Unsupported(_) => {
                gl::INVALID_OPERATION
            }
        }
    }

    pub(crate) fn pop_error(&mut self) -> u32 {
        self.sync_device_lost();
        self.finish_draw_pipelines();
        if self.context_lost {
            if !self.lost_error_emitted {
                self.lost_error_emitted = true;
                return gl::CONTEXT_LOST_WEBGL;
            }
        }
        self.errors.pop_front().unwrap_or(gl::NO_ERROR)
    }

    pub(crate) fn sync_device_lost(&mut self) {
        if !self.context_lost {
            if let Some(reason) = self.device.is_lost().map(str::to_owned) {
                self.mark_lost(&reason, false);
            }
        }
    }

    pub(crate) fn is_lost(&mut self) -> bool {
        self.sync_device_lost();
        self.context_lost
    }

    pub(crate) fn mark_lost(&mut self, reason: &str, by_ext: bool) {
        if self.context_lost {
            return;
        }
        self.context_lost = true;
        self.lost_by_extension = by_ext;
        self.restore_state = RestoreState::AwaitingEvent;
        self.lost_error_emitted = false;
        self.lost_reason = Some(reason.to_string());
        self.pending_pass = None;
        self.spare_bindings.clear();
        self.compiling_pipelines.clear();
        self.errors.clear();
        self.device.lose_context(reason);
    }

    pub(crate) fn restore(
        &mut self,
        backend: &dyn GpuBackend,
        origin: &str,
    ) -> Result<WebGlContextEventNotice, GpuError> {
        let api = if self.is_webgl2 { Web3dApi::WebGl2 } else { Web3dApi::WebGl1 };
        let fresh = Self::new(
            self.id, self.is_webgl2, self.options, self.canvas_obj, self.js_obj,
            self.drawing_buffer_width, self.drawing_buffer_height,
            backend.create_device(origin, api)?, self.strings, || false,
        )?;

        // All device state starts afresh. Keep canvas properties, diagnostics,
        // event progress and the handles given out so old objects can never alias new ones.
        self.enabled_extensions.retain(|name| *name == "WEBGL_lose_context");
        self.extension_objs.retain(|name, _| *name == "WEBGL_lose_context");
        *self = Self {
            origin_clean: self.origin_clean,
            drawing_buffer_display_p3: self.drawing_buffer_display_p3,
            gpu_diagnostics: std::mem::take(&mut self.gpu_diagnostics),
            gpu_errors_seen: std::mem::take(&mut self.gpu_errors_seen),
            enabled_extensions: std::mem::take(&mut self.enabled_extensions),
            extension_objs: std::mem::take(&mut self.extension_objs),
            restore_state: self.restore_state,
            turn_id: self.turn_id,
            buffers: self.buffers.successor(),
            vaos: self.vaos.successor(),
            textures: self.textures.successor(),
            samplers: self.samplers.successor(),
            renderbuffers: self.renderbuffers.successor(),
            framebuffers: self.framebuffers.successor(),
            shaders: self.shaders.successor(),
            programs: self.programs.successor(),
            uniform_locations: self.uniform_locations.successor(),
            syncs: self.syncs.successor(),
            queries: self.queries.successor(),
            transform_feedbacks: self.transform_feedbacks.successor(),
            next_fence_id: self.next_fence_id,
            ..fresh
        };
        Ok(WebGlContextEventNotice::ContextRestored { ctx_id: self.id, canvas_obj: self.canvas_obj })
    }

    pub(crate) fn current_vao(&self) -> &GlVao {
        self.vaos.get(&self.current_vao).unwrap_or(&self.default_vao)
    }

    pub(crate) fn current_vao_mut(&mut self) -> &mut GlVao {
        self.vaos.get_mut(&self.current_vao).unwrap_or(&mut self.default_vao)
    }

    pub(crate) fn has_fbo_attachment<F>(&self, mut pred: F) -> bool
    where
        F: FnMut(FboAttachment) -> bool,
    {
        self.framebuffers.values().filter(|f| !f.deleted).any(|f| f.attachments().any(&mut pred))
    }

    /// Detaches any slot matching `pred` from currently bound draw/read framebuffers (GL delete rule).
    pub(crate) fn detach_bound_fbo_resource(&mut self, pred: impl Fn(FboAttachment) -> bool) {
        for fbo_id in [self.draw_framebuffer, self.read_framebuffer].into_iter().flatten() {
            if let Some(fbo) = self.framebuffers.get_mut(&fbo_id) {
                for slot in &mut fbo.color {
                    if slot.is_some_and(&pred) { *slot = None; }
                }
                for slot in [&mut fbo.depth, &mut fbo.stencil, &mut fbo.depth_stencil] {
                    if slot.is_some_and(&pred) { *slot = None; }
                }
            }
        }
    }

    pub(crate) fn buffer_object(&self, id: Option<u64>) -> JsValue {
        id.and_then(|id| self.buffers.get(&id))
            .and_then(|b| b.js_obj)
            .map_or(JsValue::NULL, JsValue::from_obj)
    }

    pub(crate) fn bound_buffer_for_target(&self, target: u32) -> Result<u64, u32> {
        match target {
            gl::ARRAY_BUFFER => self.array_buffer,
            gl::ELEMENT_ARRAY_BUFFER => self.current_vao().element_array_buffer,
            gl::UNIFORM_BUFFER if self.is_webgl2 => self.uniform_buffer,
            gl::COPY_READ_BUFFER if self.is_webgl2 => self.copy_read_buffer,
            gl::COPY_WRITE_BUFFER if self.is_webgl2 => self.copy_write_buffer,
            gl::PIXEL_PACK_BUFFER if self.is_webgl2 => self.pixel_pack_buffer,
            gl::PIXEL_UNPACK_BUFFER if self.is_webgl2 => self.pixel_unpack_buffer,
            gl::TRANSFORM_FEEDBACK_BUFFER if self.is_webgl2 => self.transform_feedback_buffer,
            _ => return Err(gl::INVALID_ENUM),
        }.ok_or(gl::INVALID_OPERATION)
    }

    pub(crate) fn bound_texture_for_target(&self, target: u32) -> Result<u64, u32> {
        let u = &self.texture_units[self.active_texture_unit];
        match target {
            gl::TEXTURE_2D => u.tex_2d,
            gl::TEXTURE_CUBE_MAP
            | gl::TEXTURE_CUBE_MAP_POSITIVE_X
            | gl::TEXTURE_CUBE_MAP_NEGATIVE_X
            | gl::TEXTURE_CUBE_MAP_POSITIVE_Y
            | gl::TEXTURE_CUBE_MAP_NEGATIVE_Y
            | gl::TEXTURE_CUBE_MAP_POSITIVE_Z
            | gl::TEXTURE_CUBE_MAP_NEGATIVE_Z => u.tex_cube,
            gl::TEXTURE_3D if self.is_webgl2 => u.tex_3d,
            gl::TEXTURE_2D_ARRAY if self.is_webgl2 => u.tex_2d_array,
            _ => return Err(gl::INVALID_ENUM),
        }.ok_or(gl::INVALID_OPERATION)
    }

    pub(crate) fn resize(&mut self, width: u32, height: u32) {
        if self.is_lost() {
            return;
        }
        self.flush_pending_pass();
        match allocate_drawing_buffer(width, height, self.limits.max_texture_dim_2d,
            |w, h| self.device.resize_canvas_surface(self.surface_id, w, h)) {
            Ok(((), w, h)) => (self.drawing_buffer_width, self.drawing_buffer_height) = (w, h),
            Err(e) => self.record_gpu_error(e),
        }
    }
}
