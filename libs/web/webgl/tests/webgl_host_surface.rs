//! WebGL uploads of pinned host-surface frames against `MockGpuBackend`: the device copies
//! the frame itself, keeping the call's WebGL state, and a device that cannot gets pixels.
//! Uploads that the device refuses define nothing.

#![forbid(unsafe_code)]

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, HostTraceHook, JsException, JsRuntime, JsValue, PropFlags};
use makepad_web_types::*;
use makepad_web_webgl::{
    create_webgl_context, install_webgl, ExternalImageData, ExternalImageProvider, HostSurfaceImage,
    WebGlContextOptions, WebGlHostState,
};

struct Host(WebGlHostState);

impl HostTraceHook for Host {
    fn mark_host_roots(&mut self, tracer: &mut GcTracer<'_>) { self.0.mark_roots(tracer); }
    fn trace_host_object(&mut self, class_id: HostClassId, data_id: u64, tracer: &mut GcTracer<'_>) {
        self.0.trace_object(class_id, data_id, tracer);
    }
    fn finalize_host_object(&mut self, class_id: HostClassId, data_id: u64) { self.0.finalize_object(class_id, data_id); }
    fn host_extension_mut(&mut self, type_id: TypeId) -> Option<&mut dyn Any> {
        (type_id == TypeId::of::<WebGlHostState>()).then_some(&mut self.0 as &mut dyn Any)
    }
}

/// A device that copies no frames itself and, with `one_level`, stores a texture's first level
/// alone: every other call is the mock's, but for those `refuse` picks. A texture reads back the
/// last write at its origin, where that covers the rectangle.
struct NoFrameCopy { mock: Box<dyn GpuDevice>, one_level: bool, refuse: Arc<Refuse>, texels: HashMap<GpuTextureId, (Vec<u8>, [usize; 2])> }

/// Which coming call of each kind the device refuses, once: 1 is the next, 0 none.
#[derive(Default)]
struct Refuse { writes: AtomicUsize, copies: AtomicUsize, submits: AtomicUsize }

fn count(calls: &AtomicUsize) -> Result<(), GpuError> {
    match calls.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)) {
        Ok(1) => Err(GpuError::OutOfMemory("refused".into())),
        _ => Ok(()),
    }
}

impl GpuDevice for NoFrameCopy {
    fn is_lost(&self) -> Option<&str> { self.mock.is_lost() }
    fn lose_context(&mut self, reason: &str) { self.mock.lose_context(reason) }
    fn limits(&self) -> GpuLimits { self.mock.limits() }
    fn create_canvas_surface(&mut self, desc: CanvasSurfaceDesc) -> Result<GpuSurfaceId, GpuError> { self.mock.create_canvas_surface(desc) }
    fn resize_canvas_surface(&mut self, id: GpuSurfaceId, width: u32, height: u32) -> Result<(), GpuError> {
        self.mock.resize_canvas_surface(id, width, height)
    }
    fn destroy_canvas_surface(&mut self, id: GpuSurfaceId) { self.mock.destroy_canvas_surface(id) }
    fn present_canvas(&mut self, id: GpuSurfaceId) -> Result<GpuCanvasSurface, GpuError> { self.mock.present_canvas(id) }
    fn readback_texture(&mut self, tex: ReadbackTarget, rect: [u32; 4]) -> Result<Vec<u8>, GpuError> {
        let mocked = self.mock.readback_texture(tex, rect)?;
        let ReadbackTarget::Texture { id, .. } = tex else { return Ok(mocked) };
        let Some((data, [width, height])) = self.texels.get(&id) else { return Ok(mocked) };
        let [x, y, w, h] = rect.map(|v| v as usize);
        if x + w > *width || y + h > *height { return Ok(mocked); }
        let texel = data.len() / (width * height);
        Ok((y..y + h).flat_map(|row| &data[(row * width + x) * texel..][..w * texel]).copied().collect())
    }
    fn create_buffer(&mut self, desc: GpuBufferDesc) -> Result<GpuBufferId, GpuError> { self.mock.create_buffer(desc) }
    fn write_buffer(&mut self, id: GpuBufferId, offset: u64, data: &[u8]) -> Result<(), GpuError> { self.mock.write_buffer(id, offset, data) }
    fn read_buffer(&mut self, id: GpuBufferId, offset: u64, len: u64) -> Result<Vec<u8>, GpuError> { self.mock.read_buffer(id, offset, len) }
    fn copy_buffer(&mut self, src: GpuBufferId, src_off: u64, dst: GpuBufferId, dst_off: u64, len: u64) -> Result<(), GpuError> {
        self.mock.copy_buffer(src, src_off, dst, dst_off, len)
    }
    fn clear_buffer(&mut self, id: GpuBufferId, offset: u64, len: u64) -> Result<(), GpuError> { self.mock.clear_buffer(id, offset, len) }
    fn destroy_buffer(&mut self, id: GpuBufferId) { self.mock.destroy_buffer(id) }
    fn create_texture(&mut self, desc: GpuTextureDesc) -> Result<GpuTextureId, GpuError> { self.mock.create_texture(desc) }
    fn write_texture(&mut self, dst: GpuTextureWriteDst, data: &[u8], layout: GpuTexDataLayout) -> Result<(), GpuError> {
        if self.one_level && dst.mip_level > 0 { return Err(GpuError::Unsupported("one level".into())); }
        count(&self.refuse.writes)?;
        self.mock.write_texture(dst, data, layout)?;
        if dst.origin == [0; 3] { self.texels.insert(dst.texture, (data.to_vec(), [layout.width as usize, layout.height as usize])); }
        Ok(())
    }
    fn copy_texture(&mut self, op: GpuTextureCopyOp) -> Result<(), GpuError> {
        if self.one_level { return Err(GpuError::Unsupported("no copies".into())); }
        count(&self.refuse.copies)?;
        self.mock.copy_texture(op)
    }
    fn generate_mipmaps(&mut self, id: GpuTextureId) -> Result<(), GpuError> { self.mock.generate_mipmaps(id) }
    fn destroy_texture(&mut self, id: GpuTextureId) {
        self.texels.remove(&id);
        self.mock.destroy_texture(id)
    }
    fn compile_webgl_program(&mut self, req: WebGlProgramCompileReq) -> Result<(GpuShaderId, WebGlProgramReflection), GpuError> {
        self.mock.compile_webgl_program(req)
    }
    fn compile_wgsl_module(&mut self, source: &str) -> Result<(GpuShaderId, WgslModuleReflection), GpuError> { self.mock.compile_wgsl_module(source) }
    fn destroy_shader(&mut self, id: GpuShaderId) { self.mock.destroy_shader(id) }
    fn create_render_pipeline(&mut self, desc: GpuRenderPipelineDesc) -> Result<GpuRenderPipelineId, GpuError> { self.mock.create_render_pipeline(desc) }
    fn destroy_render_pipeline(&mut self, id: GpuRenderPipelineId) { self.mock.destroy_render_pipeline(id) }
    fn create_compute_pipeline(&mut self, desc: GpuComputePipelineDesc) -> Result<GpuComputePipelineId, GpuError> {
        self.mock.create_compute_pipeline(desc)
    }
    fn destroy_compute_pipeline(&mut self, id: GpuComputePipelineId) { self.mock.destroy_compute_pipeline(id) }
    fn submit(&mut self, commands: &[GpuCommand]) -> Result<(), GpuError> {
        count(&self.refuse.submits)?;
        self.mock.submit(commands)
    }
    fn poll(&mut self) -> Vec<GpuDeviceEvent> { self.mock.poll() }
}

struct NoFrameCopyBackend { mock: Arc<MockGpuBackend>, one_level: bool, refuse: Arc<Refuse> }

impl GpuBackend for NoFrameCopyBackend {
    fn adapter_info(&self) -> SanitizedAdapterInfo { self.mock.adapter_info() }
    fn limits(&self) -> GpuLimits { self.mock.limits() }
    fn create_device(&self, origin: &str, api: Web3dApi) -> Result<Box<dyn GpuDevice>, GpuError> {
        Ok(Box::new(NoFrameCopy { mock: self.mock.create_device(origin, api)?, one_level: self.one_level, refuse: self.refuse.clone(), texels: HashMap::new() }))
    }
    fn destroy_origin(&self, origin: &str) { self.mock.destroy_origin(origin) }
    fn stats_snapshot(&self) -> GpuServiceStats { self.mock.stats_snapshot() }
}

const REVISION: u64 = 7;

fn lease() -> SurfaceLeaseToken {
    SurfaceLeaseToken {
        context_id: 1, process_incarnation: 2,
        slot: SurfaceSlotId { surface_id: GpuSurfaceId(5), surface_incarnation: 1, slot_index: 0 }, frame_seq: 3, backing_alloc: 4,
    }
}

/// Objects with `__frame` are 4x2 host-surface frames (`tainted` ones cross-origin); the
/// pixels of those are 4x2 texels of 9.
struct Frames { pixel_reads: Arc<AtomicUsize> }

fn flag(vm: &mut Vm, val: JsValue, name: &str) -> bool {
    let Some(obj) = val.as_obj() else { return false };
    let k = vm.atoms.intern(name);
    matches!(vm.get_own(obj, k), Some((makepad_js::object::SlotValue::Data(v), _)) if vm.truthy(v))
}

impl ExternalImageProvider for Frames {
    fn resolve_surface(&mut self, vm: &mut Vm, val: JsValue) -> Result<Option<HostSurfaceImage>, JsException> {
        Ok(flag(vm, val, "__frame").then(|| HostSurfaceImage {
            lease: lease(), revision: REVISION, width: 4, height: 2, origin_clean: !flag(vm, val, "tainted"), premultiplied: true,
        }))
    }

    fn resolve_image(&mut self, vm: &mut Vm, val: JsValue) -> Result<Option<ExternalImageData>, JsException> {
        if !flag(vm, val, "__frame") { return Ok(None); }
        self.pixel_reads.fetch_add(1, Ordering::SeqCst);
        Ok(Some(ExternalImageData { width: 4, height: 2, rgba8: vec![9; 32], origin_clean: true, bitmap: None }))
    }
}

struct Gl {
    js: JsRuntime,
    host: Host,
    backend: Arc<MockGpuBackend>,
    pixel_reads: Arc<AtomicUsize>,
}

impl Gl {
    fn new(frame_copy: bool) -> Self {
        let mock = Arc::new(MockGpuBackend::new());
        let gpu: Arc<dyn GpuBackend> = if frame_copy { mock.clone() } else { Arc::new(NoFrameCopyBackend { mock: mock.clone(), one_level: false, refuse: Arc::default() }) };
        Self::over(mock, gpu)
    }

    fn over(backend: Arc<MockGpuBackend>, gpu: Arc<dyn GpuBackend>) -> Self {
        let mut host = Host(WebGlHostState::new(gpu, "https://frames.test".to_string()));
        let pixel_reads = Arc::new(AtomicUsize::new(0));
        host.0.set_external_image_provider(Some(Box::new(Frames { pixel_reads: pixel_reads.clone() })));
        let mut js = JsRuntime::new();
        js.with_context(None, |cx| {
            install_webgl(cx, &mut host.0)?;
            let canvas = cx.vm.new_object();
            let (_, gl) = create_webgl_context(cx.vm, &mut host.0, JsValue::from_obj(canvas), 64, 64, true, WebGlContextOptions::default())?;
            let k = cx.vm.atoms.intern("gl");
            cx.vm.define_value(cx.vm.global, k, gl, PropFlags::DEFAULT);
            Ok(())
        })
        .expect("WebGL 2 context");
        Self { js, host, backend, pixel_reads }
    }

    /// A device that refuses the calls `Refuse` picks.
    fn refusing() -> (Self, Arc<Refuse>) {
        let (mock, refuse) = (Arc::new(MockGpuBackend::new()), Arc::new(Refuse::default()));
        let gpu = NoFrameCopyBackend { mock: mock.clone(), one_level: false, refuse: refuse.clone() };
        (Self::over(mock, Arc::new(gpu)), refuse)
    }

    fn eval(&mut self, src: &str) -> String {
        match self.js.eval_with_host(src, "test.js", &mut self.host) {
            Ok(v) => self.js.to_rust_string(v).unwrap_or_default(),
            Err(e) => panic!("JS threw: {}", self.js.describe_exception(&e)),
        }
    }
}

const FRAME: &str = "{ __frame: true }";

#[test]
fn frame_uploads_go_to_the_device_with_the_calls_state() {
    let mut h = Gl::new(true);
    h.eval("gl.bindTexture(gl.TEXTURE_2D, gl.createTexture());
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, 8, 4, 0, gl.RGBA, gl.UNSIGNED_BYTE, null);
        gl.texImage2D(gl.TEXTURE_2D, 1, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, { __frame: true });");
    assert_eq!(h.eval("gl.getError()"), "0");
    let writes = h.backend.snapshot_record().texture_writes.len();
    let [level1] = h.backend.snapshot_record().video_uploads[..] else { panic!("one upload") };
    assert_eq!((level1.dst.mip_level, level1.dst.origin, level1.dst_size), (1, [0, 0, 0], [4, 2]));
    assert_eq!((level1.source, level1.source_revision, level1.source_rect), (lease(), REVISION, [0, 0, 4, 2]));
    assert_eq!((level1.format, level1.channels, level1.origin_clean), (GpuTextureFormat::Rgba8Unorm, GpuUploadChannels::Rgba, true));
    assert_eq!(level1.unpack, GpuUnpack { flip_y: false, premultiply_alpha: false, color: GpuUnpackColor::Srgb });

    h.eval("gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, true);
        gl.pixelStorei(gl.UNPACK_PREMULTIPLY_ALPHA_WEBGL, true);
        gl.pixelStorei(gl.UNPACK_COLORSPACE_CONVERSION_WEBGL, gl.NONE);
        gl.pixelStorei(gl.UNPACK_SKIP_PIXELS, 1);
        gl.pixelStorei(gl.UNPACK_SKIP_ROWS, 1);
        gl.texSubImage2D(gl.TEXTURE_2D, 0, 3, 2, 2, 1, gl.RGBA, gl.UNSIGNED_BYTE, { __frame: true });");
    assert_eq!(h.eval("gl.getError()"), "0");
    let record = h.backend.snapshot_record();
    let [_, sub] = record.video_uploads[..] else { panic!("two uploads") };
    assert_eq!((sub.dst.mip_level, sub.dst.origin, sub.dst_size, sub.source_rect), (0, [3, 2, 0], [2, 1], [1, 1, 2, 1]));
    assert_eq!(sub.unpack, GpuUnpack { flip_y: true, premultiply_alpha: true, color: GpuUnpackColor::None });
    assert_eq!(sub.dst.texture, level1.dst.texture, "one texture holds both levels");
    assert_eq!(record.texture_writes.len(), writes, "no pixels were written for either frame");
    assert_eq!(h.pixel_reads.load(Ordering::SeqCst), 0, "no pixels were read");

    h.eval(&format!("gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, gl.LUMINANCE, gl.UNSIGNED_BYTE, {FRAME})"));
    assert_eq!(h.eval("gl.getError()"), "1282", "luminance does not match the RGBA texture: the CPU path's INVALID_OPERATION");
    assert_eq!(h.backend.snapshot_record().video_uploads.len(), 2, "a refused call copies nothing");
}

#[test]
fn frame_uploads_fall_back_to_pixels_when_the_device_cannot_copy() {
    let mut h = Gl::new(false);
    h.eval(&format!("gl.bindTexture(gl.TEXTURE_2D, gl.createTexture());
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, {FRAME});"));
    assert_eq!(h.eval("gl.getError()"), "0");
    let record = h.backend.snapshot_record();
    assert!(record.video_uploads.is_empty());
    assert_eq!(record.texture_writes.last().unwrap().data, vec![9; 32], "the frame's pixels reached the texture");
    assert_eq!(h.pixel_reads.load(Ordering::SeqCst), 1);
    h.eval(&format!("gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, gl.RGBA, gl.UNSIGNED_BYTE, {FRAME});"));
    assert_eq!(h.eval("gl.getError()"), "0");
    assert_eq!(h.pixel_reads.load(Ordering::SeqCst), 2);
}

#[test]
fn tainted_frames_throw_and_upload_nothing() {
    let mut h = Gl::new(true);
    let name = h.eval("gl.bindTexture(gl.TEXTURE_2D, gl.createTexture());
        let name = null;
        try { gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, { __frame: true, tainted: true }); }
        catch (e) { name = e.name; }
        name");
    assert_eq!(name, "SecurityError");
    assert!(h.backend.snapshot_record().video_uploads.is_empty());
    assert_eq!(h.pixel_reads.load(Ordering::SeqCst), 0);
}

/// A refused definition leaves its texture as it was: a new level stays undefined, so a texture
/// becomes mip-complete only by levels the device stores, and a defined one keeps its image.
#[test]
fn a_refused_level_changes_nothing() {
    let mock = Arc::new(MockGpuBackend::new());
    let mut h = Gl::over(mock.clone(), Arc::new(NoFrameCopyBackend { mock: mock.clone(), one_level: true, refuse: Arc::default() }));
    mock.set_next_webgl_reflection(Ok(WebGlProgramReflection {
        version: WebGlShaderVersion::Es300, frag_output_mask: 1,
        uniforms: vec![WebGlActiveUniform { name: "u".into(), location: 0, var_type: GpuShaderVarType::Sampler2d, size: 1,
            byte_offset: 0, array_stride: 0, matrix_stride: 0, block_index: -1, sampler_slot: Some(0) }],
        ..Default::default()
    }));
    h.eval(r##"const T = gl.TEXTURE_2D, R = gl.RGBA, B = gl.UNSIGNED_BYTE, program = gl.createProgram();
        for (const [type, body] of [[gl.VERTEX_SHADER, "gl_Position = vec4(0.0);"], [gl.FRAGMENT_SHADER, "c = vec4(1.0);"]]) {
            const s = gl.createShader(type);
            gl.shaderSource(s, "#version 300 es\nprecision highp float; " + (type === gl.FRAGMENT_SHADER ? "out vec4 c; " : "") + "void main() { " + body + " }");
            gl.compileShader(s);
            gl.attachShader(program, s);
        }
        gl.linkProgram(program);
        gl.useProgram(program);
        const level = (l, w, h, make) => {
            if (make) make(); else gl.texImage2D(T, l, R, w, h, 0, R, B, new Uint8Array(4 * w * h));
            return gl.getError();
        };
        const base = (w, h) => { gl.bindTexture(T, gl.createTexture()); return level(0, w, h); };
        // An empty update needs an image to be in.
        const defined = l => { gl.texSubImage2D(T, l, 0, 0, 0, 0, R, B, new Uint8Array(0)); return gl.getError() === 0; };
        const draw = filter => { gl.texParameteri(T, gl.TEXTURE_MIN_FILTER, filter); gl.drawArrays(gl.TRIANGLES, 0, 3); gl.flush(); return gl.getError(); };"##);
    // What a draw reads: the bound texture or the stand-in for an incomplete one.
    let read = |h: &mut Gl, filter: &str| {
        assert_eq!(h.eval(&format!("draw(gl.{filter})")), "0");
        let record = h.backend.snapshot_record();
        let read = record.submitted_commands.iter().rev().find_map(|c| match c {
            GpuCommand::RenderPass { commands, .. } => commands.iter().rev().find_map(|c| match c {
                GpuRenderPassCmd::SetBindings(b) => b.iter().find_map(|b| match b {
                    GpuResourceBinding::Texture { texture, .. } => Some(*texture),
                    _ => None,
                }),
                _ => None,
            }),
            _ => None,
        });
        read.expect("a sampled texture")
    };
    let own = |h: &Gl| h.backend.snapshot_record().texture_writes.last().unwrap().dst.texture;
    // Pixels, a frame's pixels and a copy.
    for (w, l, make) in [
        (2, 2, "null"),
        (8, 4, "() => gl.texImage2D(T, 1, R, R, B, { __frame: true })"),
        (2, 2, "() => gl.copyTexImage2D(T, 1, R, 0, 0, 1, 1, 0)"),
    ] {
        assert_eq!(h.eval(&format!("base({w}, {l})")), "0");
        let texture = own(&h);
        assert_ne!(h.eval(&format!("level(1, {w} / 2, {l} / 2, {make})")), "0", "{make}");
        assert_eq!(h.eval("[defined(0), defined(1)].join()"), "true,false", "{make}");
        assert_ne!(read(&mut h, "NEAREST_MIPMAP_NEAREST"), texture, "{make}");
        assert_eq!(read(&mut h, "NEAREST"), texture, "{make}");
    }
    let stand_in = read(&mut h, "NEAREST_MIPMAP_NEAREST");

    // A level of another size has its own texture, whose first level it is. It outlives its
    // refused successor, texels included.
    h.eval("const fill = (l, s, v) => gl.texImage2D(T, l, R, s, s, 0, R, B, new Uint8Array(4 * s * s).fill(v));
        const fb = gl.createFramebuffer();
        const attach = (l, t) => { gl.bindFramebuffer(gl.FRAMEBUFFER, fb); gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, T, t, l); };
        // Another level than the base one attaches only to a mip-complete texture.
        const pixels = (l, s) => {
            gl.texParameteri(T, gl.TEXTURE_BASE_LEVEL, l);
            attach(l, gl.getParameter(gl.TEXTURE_BINDING_2D));
            const out = new Uint8Array(4 * s * s);
            gl.readPixels(0, 0, s, s, R, B, out);
            gl.bindFramebuffer(gl.FRAMEBUFFER, null);
            gl.texParameteri(T, gl.TEXTURE_BASE_LEVEL, 0);
            return gl.getError() + ':' + [...new Set(out)];
        };");
    assert_eq!(h.eval("[base(2, 2), fill(1, 2, 7), pixels(1, 2)].join()"), "0,,0:7");
    let kept = own(&h);
    let vram = h.backend.stats_snapshot();
    assert_eq!(h.eval("[level(1, 1, 1) !== 0, defined(1), defined(0), pixels(1, 2)].join()"), "true,true,true,0:7");
    h.eval("gl.texParameteri(T, gl.TEXTURE_BASE_LEVEL, 1)");
    assert_eq!(read(&mut h, "NEAREST"), kept, "a draw samples the kept image");
    assert_eq!(h.backend.stats_snapshot(), vram, "the refused image is gone, the others are not");
    h.eval("gl.texParameteri(T, gl.TEXTURE_BASE_LEVEL, 0)");
    assert_eq!(h.eval("[level(0, 2, 2), defined(0)].join()"), "0,true");

    // Compressed level 0 fits the stored level 1, which the device cannot copy into it.
    h.eval("const etc = gl.getExtension('WEBGL_compressed_texture_etc').COMPRESSED_RGB8_ETC2, block = new Uint8Array(8);
        const packed = (l, s) => { gl.compressedTexImage2D(T, l, etc, s, s, 0, block); return gl.getError(); };
        // Only a defined level takes an update.
        const holds = (l, s) => { gl.compressedTexSubImage2D(T, l, 0, 0, s, s, etc, block); return gl.getError() === 0; };
        gl.bindTexture(T, gl.createTexture());");
    assert_eq!(h.eval("packed(1, 1)"), "0");
    let vram = h.backend.stats_snapshot();
    assert_eq!(h.eval("[packed(0, 2) !== 0, holds(0, 2), holds(1, 1)].join()"), "true,false,true");
    for filter in ["NEAREST_MIPMAP_NEAREST", "NEAREST"] { assert_eq!(read(&mut h, filter), stand_in, "{filter}"); }
    assert_eq!(h.backend.stats_snapshot(), vram);

    // The same calls define the level on a device that stores it.
    let mut h = Gl::new(true);
    assert_eq!(h.eval("const T = gl.TEXTURE_2D, up = (l, s) => gl.texImage2D(T, l, gl.RGBA, s, s, 0, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(4 * s * s));
        gl.bindTexture(T, gl.createTexture()); up(0, 2); up(1, 1);
        gl.texSubImage2D(T, 1, 0, 0, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(4)); gl.getError()"), "0");
}

/// A pass the device refuses gives the first clear of its depth image back, and a refused
/// definition that submits that pass does not take it again.
#[test]
fn a_refused_definition_keeps_the_clear_of_a_refused_pass() {
    let (mut h, refuse) = Gl::refusing();
    h.eval("const T = gl.TEXTURE_2D, depth = pixels => gl.texImage2D(T, 0, gl.DEPTH24_STENCIL8, 4, 4, 0, gl.DEPTH_STENCIL, gl.UNSIGNED_INT_24_8, pixels);
        gl.bindTexture(T, gl.createTexture());
        depth(null);
        gl.bindFramebuffer(gl.FRAMEBUFFER, gl.createFramebuffer());
        gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.DEPTH_STENCIL_ATTACHMENT, T, gl.getParameter(gl.TEXTURE_BINDING_2D), 0);
        gl.clear(gl.STENCIL_BUFFER_BIT);");
    assert!(h.backend.snapshot_record().submitted_commands.is_empty(), "the pass is pending");
    refuse.submits.store(1, Ordering::SeqCst);
    refuse.writes.store(1, Ordering::SeqCst);
    h.eval("depth(new Uint32Array(16))");
    assert_eq!([&refuse.submits, &refuse.writes].map(|n| n.load(Ordering::SeqCst)), [0, 0], "both calls were refused");
    h.eval("while (gl.getError()); gl.clear(gl.STENCIL_BUFFER_BIT); gl.flush();");
    assert_eq!(h.eval("gl.getError()"), "0");
    let record = h.backend.snapshot_record();
    let Some(GpuCommand::RenderPass { depth_stencil_attachment: Some(ds), .. }) = record.submitted_commands.last() else { panic!("a depth pass") };
    assert_eq!(ds.depth_load_op, Some(GpuLoadOp::Clear(1.0)), "the depth texels still get their first clear");
}

/// A copy partly or wholly outside its source zeros the texels the source misses, and leaves a
/// level whose storage it reuses alone when any of its calls is refused.
#[test]
fn a_refused_clipped_copy_changes_no_texel() {
    let (mut h, refuse) = Gl::refusing();
    h.eval("const T = gl.TEXTURE_2D, R = gl.RGBA, B = gl.UNSIGNED_BYTE;
        const fill = v => { gl.bindTexture(T, gl.createTexture()); gl.texImage2D(T, 0, R, 4, 4, 0, R, B, new Uint8Array(64).fill(v)); };
        fill(3);
        gl.bindFramebuffer(gl.FRAMEBUFFER, gl.createFramebuffer());
        gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, T, gl.getParameter(gl.TEXTURE_BINDING_2D), 0);
        fill(5);");
    let texture = h.backend.snapshot_record().texture_writes.last().unwrap().dst.texture;
    // The calls that changed the texture.
    let changes = |h: &Gl| {
        let record = h.backend.snapshot_record();
        let copies = record.texture_copies.iter().filter(|c| matches!(c.dst, GpuTextureCopyEndpoint::Texture { texture: t, .. } if t == texture));
        record.texture_writes.iter().filter(|w| w.dst.texture == texture).count() + copies.count()
    };
    for (x, covered) in [(-1, 1..4), (-9, 0..0)] {
        let before = changes(&h);
        let mut refused = 0;
        loop {
            refuse.writes.store(refused + 1, Ordering::SeqCst);
            let error = h.eval(&format!("gl.copyTexImage2D(T, 0, R, {x}, 0, 4, 4, 0); gl.getError()"));
            if error == "0" { break; }
            refused += 1;
            assert_eq!(changes(&h), before, "x {x}, refused write {refused}");
        }
        refuse.writes.store(0, Ordering::SeqCst);
        assert!(refused > 0, "x {x}");
        let expected: Vec<u8> = (0..64).map(|i| if covered.contains(&(i / 4 % 4)) { 3 } else { 0 }).collect();
        let record = h.backend.snapshot_record();
        let write = record.texture_writes.last().unwrap();
        assert_eq!((write.dst.texture, &write.data), (texture, &expected), "x {x}");
    }
}

/// `readPixels` and a clipped copy over reused storage take one byte a texel from R8 and two from
/// RG8, the layout every device reads them back in.
#[test]
fn narrow_texels_keep_their_values_in_reads_and_clipped_copies() {
    for (internal, format, texel) in [("R8", "RED", 1), ("RG8", "RG", 2)] {
        let (mut h, _) = Gl::refusing();
        h.eval(&format!("const T = gl.TEXTURE_2D, I = gl.{internal};
            const fill = value => {{ gl.bindTexture(T, gl.createTexture());
                gl.texImage2D(T, 0, I, 4, 4, 0, gl.{format}, gl.UNSIGNED_BYTE, Uint8Array.from({{ length: 16 * {texel} }}, (_, i) => value(i))); }};
            fill(i => 7 * i + 1);
            gl.bindFramebuffer(gl.FRAMEBUFFER, gl.createFramebuffer());
            gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, T, gl.getParameter(gl.TEXTURE_BINDING_2D), 0);
            fill(() => 5);"));
        // Channel `c` of the source's texel `(x, y)`, or None where the source has no texel.
        let source = |x: i32, y: i32, c: i32| ((0..4).contains(&x) && (0..4).contains(&y)).then(|| (7 * ((y * 4 + x) * texel + c) + 1) as u8);
        let texture = h.backend.snapshot_record().texture_writes.last().unwrap().dst.texture;
        for (x, y) in [(0, 0), (-1, 1), (2, -1)] {
            // Pixels outside the framebuffer keep what the array held.
            let expected: Vec<String> = (0..64).map(|i| {
                let (sx, sy, c) = (i / 4 % 4 + x, i / 16 + y, i % 4);
                let missing = if c == 3 { 255 } else { 0 };
                source(sx, sy, 0).map_or(9, |_| if c < texel { source(sx, sy, c).unwrap() } else { missing }).to_string()
            }).collect();
            let read = h.eval(&format!("{{ const out = new Uint8Array(64).fill(9);
                gl.readPixels({x}, {y}, 4, 4, gl.RGBA, gl.UNSIGNED_BYTE, out); gl.getError() + ':' + out.join() }}"));
            assert_eq!(read, format!("0:{}", expected.join(",")), "{internal} read from {x},{y}");

            if (x, y) == (0, 0) { continue; }
            assert_eq!(h.eval(&format!("gl.copyTexImage2D(T, 0, I, {x}, {y}, 4, 4, 0); gl.getError()")), "0");
            let expected: Vec<u8> = (0..16 * texel).map(|i| source(i / texel % 4 + x, i / texel / 4 + y, i % texel).unwrap_or(0)).collect();
            let record = h.backend.snapshot_record();
            let write = record.texture_writes.last().unwrap();
            assert_eq!((write.dst.texture, &write.data), (texture, &expected), "{internal} copied from {x},{y}");
        }
    }
}

/// `generateMipmap` over a part of an allocation changes no level when any of its copies is
/// refused. When it succeeds, one allocation holds the levels of the part and those outside it.
#[test]
fn a_refused_mipmap_changes_no_level() {
    // The levels of the texture, its base level and its last one.
    for (levels, base, max) in [(0..=3, 0, 2), (1..=3, 2, 1000)] {
        let (mut h, refuse) = Gl::refusing();
        h.eval(&format!("const T = gl.TEXTURE_2D, R = gl.RGBA, B = gl.UNSIGNED_BYTE;
            gl.bindTexture(T, gl.createTexture());
            for (let l = {}; l <= 3; l++) gl.texImage2D(T, l, R, 8 >> l, 8 >> l, 0, R, B, new Uint8Array(4 * (8 >> l) ** 2));
            gl.texParameteri(T, gl.TEXTURE_BASE_LEVEL, {base});
            gl.texParameteri(T, gl.TEXTURE_MAX_LEVEL, {max});", levels.start()));
        // Where each level is, by the write of one of its texels.
        let images = |h: &mut Gl| levels.clone().map(|l| {
            assert_eq!(h.eval(&format!("gl.texSubImage2D(T, {l}, 0, 0, 1, 1, R, B, new Uint8Array(4)); gl.getError()")), "0");
            let dst = h.backend.snapshot_record().texture_writes.last().unwrap().dst;
            (dst.texture, dst.mip_level)
        }).collect::<Vec<_>>();
        let (before, vram) = (images(&mut h), h.backend.stats_snapshot());
        let old = before[0].0;
        let mut refused = 0;
        loop {
            refuse.copies.store(refused + 1, Ordering::SeqCst);
            if h.eval("gl.generateMipmap(T); gl.getError()") == "0" { break; }
            refused += 1;
            assert_eq!(images(&mut h), before, "base {base}, refused copy {refused}");
            assert_eq!(h.backend.stats_snapshot(), vram, "base {base}, refused copy {refused}");
        }
        refuse.copies.store(0, Ordering::SeqCst);
        assert!(refused > 2, "base {base}: several copies");
        let after = images(&mut h);
        assert_ne!(after[0].0, old, "base {base}: the levels are in a new allocation");
        assert_eq!(after, before.iter().map(|&(_, mip)| (after[0].0, mip)).collect::<Vec<_>>(), "base {base}");
        assert_eq!(h.backend.stats_snapshot(), vram, "base {base}: the old allocation is gone");
        // Every level of it was copied, and none into the old one.
        let record = h.backend.snapshot_record();
        let copied = |id| {
            let mut mips: Vec<_> = record.texture_copies.iter().filter_map(|c| match c.dst {
                GpuTextureCopyEndpoint::Texture { texture, mip_level, .. } if texture == id => Some(mip_level),
                _ => None,
            }).collect();
            mips.sort_unstable();
            mips
        };
        assert_eq!(copied(old), Vec::<u32>::new(), "base {base}");
        assert_eq!(copied(after[0].0), before.iter().map(|&(_, mip)| mip).collect::<Vec<_>>(), "base {base}");
    }
}
