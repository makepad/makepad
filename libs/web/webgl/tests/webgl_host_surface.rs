//! WebGL uploads of pinned host-surface frames against `MockGpuBackend`: the device copies
//! the frame itself, keeping the call's WebGL state, and a device that cannot gets pixels.

#![forbid(unsafe_code)]

use std::any::{Any, TypeId};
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

/// A device that copies no frames itself: every other call is the mock's.
struct NoFrameCopy(Box<dyn GpuDevice>);

impl GpuDevice for NoFrameCopy {
    fn is_lost(&self) -> Option<&str> { self.0.is_lost() }
    fn lose_context(&mut self, reason: &str) { self.0.lose_context(reason) }
    fn limits(&self) -> GpuLimits { self.0.limits() }
    fn create_canvas_surface(&mut self, desc: CanvasSurfaceDesc) -> Result<GpuSurfaceId, GpuError> { self.0.create_canvas_surface(desc) }
    fn resize_canvas_surface(&mut self, id: GpuSurfaceId, width: u32, height: u32) -> Result<(), GpuError> {
        self.0.resize_canvas_surface(id, width, height)
    }
    fn destroy_canvas_surface(&mut self, id: GpuSurfaceId) { self.0.destroy_canvas_surface(id) }
    fn present_canvas(&mut self, id: GpuSurfaceId) -> Result<GpuCanvasSurface, GpuError> { self.0.present_canvas(id) }
    fn readback_texture(&mut self, tex: ReadbackTarget, rect: [u32; 4]) -> Result<Vec<u8>, GpuError> { self.0.readback_texture(tex, rect) }
    fn create_buffer(&mut self, desc: GpuBufferDesc) -> Result<GpuBufferId, GpuError> { self.0.create_buffer(desc) }
    fn write_buffer(&mut self, id: GpuBufferId, offset: u64, data: &[u8]) -> Result<(), GpuError> { self.0.write_buffer(id, offset, data) }
    fn read_buffer(&mut self, id: GpuBufferId, offset: u64, len: u64) -> Result<Vec<u8>, GpuError> { self.0.read_buffer(id, offset, len) }
    fn copy_buffer(&mut self, src: GpuBufferId, src_off: u64, dst: GpuBufferId, dst_off: u64, len: u64) -> Result<(), GpuError> {
        self.0.copy_buffer(src, src_off, dst, dst_off, len)
    }
    fn clear_buffer(&mut self, id: GpuBufferId, offset: u64, len: u64) -> Result<(), GpuError> { self.0.clear_buffer(id, offset, len) }
    fn destroy_buffer(&mut self, id: GpuBufferId) { self.0.destroy_buffer(id) }
    fn create_texture(&mut self, desc: GpuTextureDesc) -> Result<GpuTextureId, GpuError> { self.0.create_texture(desc) }
    fn write_texture(&mut self, dst: GpuTextureWriteDst, data: &[u8], layout: GpuTexDataLayout) -> Result<(), GpuError> {
        self.0.write_texture(dst, data, layout)
    }
    fn copy_texture(&mut self, op: GpuTextureCopyOp) -> Result<(), GpuError> { self.0.copy_texture(op) }
    fn generate_mipmaps(&mut self, id: GpuTextureId) -> Result<(), GpuError> { self.0.generate_mipmaps(id) }
    fn destroy_texture(&mut self, id: GpuTextureId) { self.0.destroy_texture(id) }
    fn compile_webgl_program(&mut self, req: WebGlProgramCompileReq) -> Result<(GpuShaderId, WebGlProgramReflection), GpuError> {
        self.0.compile_webgl_program(req)
    }
    fn compile_wgsl_module(&mut self, source: &str) -> Result<(GpuShaderId, WgslModuleReflection), GpuError> { self.0.compile_wgsl_module(source) }
    fn destroy_shader(&mut self, id: GpuShaderId) { self.0.destroy_shader(id) }
    fn create_render_pipeline(&mut self, desc: GpuRenderPipelineDesc) -> Result<GpuRenderPipelineId, GpuError> { self.0.create_render_pipeline(desc) }
    fn destroy_render_pipeline(&mut self, id: GpuRenderPipelineId) { self.0.destroy_render_pipeline(id) }
    fn create_compute_pipeline(&mut self, desc: GpuComputePipelineDesc) -> Result<GpuComputePipelineId, GpuError> {
        self.0.create_compute_pipeline(desc)
    }
    fn destroy_compute_pipeline(&mut self, id: GpuComputePipelineId) { self.0.destroy_compute_pipeline(id) }
    fn submit(&mut self, commands: &[GpuCommand]) -> Result<(), GpuError> { self.0.submit(commands) }
    fn poll(&mut self) -> Vec<GpuDeviceEvent> { self.0.poll() }
}

struct NoFrameCopyBackend(Arc<MockGpuBackend>);

impl GpuBackend for NoFrameCopyBackend {
    fn adapter_info(&self) -> SanitizedAdapterInfo { self.0.adapter_info() }
    fn limits(&self) -> GpuLimits { self.0.limits() }
    fn create_device(&self, origin: &str, api: Web3dApi) -> Result<Box<dyn GpuDevice>, GpuError> {
        Ok(Box::new(NoFrameCopy(self.0.create_device(origin, api)?)))
    }
    fn destroy_origin(&self, origin: &str) { self.0.destroy_origin(origin) }
    fn stats_snapshot(&self) -> GpuServiceStats { self.0.stats_snapshot() }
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
        let backend = Arc::new(MockGpuBackend::new());
        let gpu: Arc<dyn GpuBackend> = if frame_copy { backend.clone() } else { Arc::new(NoFrameCopyBackend(backend.clone())) };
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
