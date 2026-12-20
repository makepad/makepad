#![forbid(unsafe_code)]
//! WebGL 1/2 and WebGPU end to end through a tab: the opt-in gate, compositing on the host's
//! real GPU (`HalGpuBackend`), and scenes in the shape Three.js draws them. The Three.js-shaped
//! pages are written here (no download, no third-party source): they make the calls Three.js
//! r160+ makes, with its shader code, and every shader goes through the real compiler.
use makepad_web_gpu_core::HalGpuBackend;
use makepad_web_gpu_shader::{compile_webgl_program, compile_wgsl_module, CompiledShaderBlob, ShaderCompileLimits, ShaderTargetDialect};
use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_web_types::*;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const ORIGIN: &str = "https://example.test";

fn config(policy: WebGpuPolicy, backend: Option<Arc<dyn GpuBackend>>, store: Option<Arc<Web3dPermissionStore>>) -> RuntimeConfig {
    RuntimeConfig { web_gpu_policy: policy, gpu_backend: backend, web_3d_permissions: store, ..RuntimeConfig::default() }
}

struct Tab {
    page: PageSession,
    events: Vec<RuntimeEvent>,
}

impl Tab {
    fn open(config: RuntimeConfig, transport: MockTransport, url: &str, html: &str) -> Tab {
        let page = PageSession::with_transport(Size::new(800.0, 600.0), config, transport);
        let mut tab = Tab { page, events: Vec::new() };
        tab.send(PageCommand::LoadHtml { base_url: url.into(), html: html.into() });
        tab.idle();
        tab
    }

    fn send(&mut self, cmd: PageCommand) -> Vec<RuntimeEvent> {
        let events = self.page.handle_command(cmd, &mut FixedTextMeasurer);
        self.events.extend(events.iter().cloned());
        events
    }

    fn idle(&mut self) {
        let events = self.page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(10));
        self.events.extend(events);
    }

    /// One animation frame: timers, `requestAnimationFrame` callbacks, then the 3D present.
    fn frame(&mut self) -> Vec<RuntimeEvent> {
        let events = self.page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
        self.events.extend(events.iter().cloned());
        events
    }

    fn eval(&mut self, source: &str) -> String {
        let events = self.send(PageCommand::EvalJs { id: 1, source: source.into() });
        let errors: Vec<_> = events.iter().filter_map(|e| match e {
            RuntimeEvent::Page(PageEvent::Console { level: 3, message }) => Some(message.clone()),
            _ => None,
        }).collect();
        events.iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                assert!(ok, "evaluating {source}: {value} {errors:?}");
                Some(value.clone())
            }
            _ => None,
        }).expect("an EvalJs result")
    }

    /// Runs up to `max` frames until `cond` (a JS expression) is true, then paces further frames
    /// against the workers' answers (fetches, decodes) for a while: on a loaded machine a
    /// document can arrive late and still need its animation frames. Panics with `what` if
    /// `cond` never is true.
    fn until(&mut self, cond: &str, max: usize, what: &str) {
        for _ in 0..max {
            if self.eval(cond) == "true" { return; }
            self.frame();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if self.eval(cond) == "true" { return; }
            std::thread::sleep(Duration::from_millis(2));
            let events = self.page.poll(&mut FixedTextMeasurer);
            self.events.extend(events);
            self.frame();
        }
        let errors = self.console(3);
        let state = self.eval("JSON.stringify(window.r)");
        panic!("{what}: `{cond}` never became true; page errors: {errors:?}; r = {state}");
    }

    fn console(&self, level: u8) -> Vec<String> {
        self.events.iter().filter_map(|e| match e {
            RuntimeEvent::Page(PageEvent::Console { level: l, message }) if *l == level => Some(message.clone()),
            _ => None,
        }).collect()
    }

    fn notices(&self) -> (Vec<Web3dApi>, Vec<Web3dApi>) {
        let mut blocked = Vec::new();
        let mut active = Vec::new();
        for e in &self.events {
            match e {
                RuntimeEvent::Page(PageEvent::Web3dBlocked { origin, api }) => { assert_eq!(origin, ORIGIN); blocked.push(*api); }
                RuntimeEvent::Page(PageEvent::Web3dActive { origin, api }) => { assert_eq!(origin, ORIGIN); active.push(*api); }
                _ => {}
            }
        }
        (blocked, active)
    }

    fn gpu_frames(&self) -> Vec<(u64, GpuCanvasBacking, u32, u32)> {
        self.events.iter().filter_map(|e| match e {
            RuntimeEvent::Resource(ResourceOp::PutCanvasGpu { handle, surface }) =>
                Some((handle.0, surface.backing.clone(), surface.width, surface.height)),
            _ => None,
        }).collect()
    }

    fn assert_clean(&self, what: &str) {
        let errors = self.console(3);
        assert!(errors.is_empty(), "{what}: page errors {errors:?}");
        assert_eq!(self.page.stats().js_errors, 0, "{what}: script errors");
    }
}

/// The host GPU, or `None` when this box has none (then the HAL runs headless and draws nothing).
fn hal() -> (Arc<HalGpuBackend>, bool) {
    let backend = Arc::new(HalGpuBackend::new());
    let rasters = backend.backend_name() != "hal-headless";
    (backend, rasters)
}

fn hal_tab(html: &str) -> (Tab, Arc<HalGpuBackend>, bool) {
    let (backend, rasters) = hal();
    let config = config(WebGpuPolicy::AllowAll, Some(backend.clone() as Arc<dyn GpuBackend>), None);
    (Tab::open(config, MockTransport::default(), &format!("{ORIGIN}/"), html), backend, rasters)
}

/// Shared JS: column-major mat4 helpers, a readPixels probe and a cube/sphere builder.
const JS_MATH: &str = r#"
const M = {
  persp(fov, aspect, n, f) { const t = 1 / Math.tan(fov / 2), r = 1 / (n - f);
    return [t/aspect,0,0,0, 0,t,0,0, 0,0,(n+f)*r,-1, 0,0,2*n*f*r,0]; },
  mul(a, b) { const o = new Array(16).fill(0);
    for (let c = 0; c < 4; c++) for (let r = 0; r < 4; r++) for (let k = 0; k < 4; k++) o[c*4+r] += a[k*4+r] * b[c*4+k];
    return o; },
  rotY(a) { const c = Math.cos(a), s = Math.sin(a); return [c,0,-s,0, 0,1,0,0, s,0,c,0, 0,0,0,1]; },
  rotX(a) { const c = Math.cos(a), s = Math.sin(a); return [1,0,0,0, 0,c,s,0, 0,-s,c,0, 0,0,0,1]; },
  trans(x, y, z) { return [1,0,0,0, 0,1,0,0, 0,0,1,0, x,y,z,1]; },
  normal3(m) { return [m[0],m[1],m[2], m[4],m[5],m[6], m[8],m[9],m[10]]; },
};
function pixel(gl, x, y) { const p = new Uint8Array(4); gl.readPixels(x, y, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, p); return Array.from(p); }
function near(p, q, tol) { return p.every((v, i) => Math.abs(v - q[i]) <= tol); }
function cube() {
  const faces = [[0,0,1],[0,0,-1],[1,0,0],[-1,0,0],[0,1,0],[0,-1,0]];
  const pos = [], nrm = [], uv = [], idx = [];
  faces.forEach((n, f) => {
    const u = n[0] !== 0 ? [0,1,0] : [1,0,0], v = [n[1]*u[2]-n[2]*u[1], n[2]*u[0]-n[0]*u[2], n[0]*u[1]-n[1]*u[0]];
    for (const [a, b] of [[-1,-1],[1,-1],[1,1],[-1,1]]) {
      pos.push(0.5*(n[0]+a*u[0]+b*v[0]), 0.5*(n[1]+a*u[1]+b*v[1]), 0.5*(n[2]+a*u[2]+b*v[2]));
      nrm.push(...n); uv.push((a+1)/2, (b+1)/2);
    }
    const o = f * 4; idx.push(o, o+1, o+2, o, o+2, o+3);
  });
  return { pos: new Float32Array(pos), nrm: new Float32Array(nrm), uv: new Float32Array(uv), idx: new Uint16Array(idx) };
}
function sphere(seg, rings) {
  const pos = [], idx = [];
  for (let r = 0; r <= rings; r++) for (let s = 0; s <= seg; s++) {
    const th = r / rings * Math.PI, ph = s / seg * 2 * Math.PI;
    pos.push(Math.sin(th) * Math.cos(ph), Math.cos(th), Math.sin(th) * Math.sin(ph));
  }
  for (let r = 0; r < rings; r++) for (let s = 0; s < seg; s++) {
    const a = r * (seg + 1) + s, b = a + seg + 1; idx.push(a, b, a + 1, b, b + 1, a + 1);
  }
  return { pos: new Float32Array(pos), idx: new Uint16Array(idx) };
}
function program(gl, vs, fs) {
  const p = gl.createProgram();
  for (const [type, src] of [[gl.VERTEX_SHADER, vs], [gl.FRAGMENT_SHADER, fs]]) {
    const s = gl.createShader(type); gl.shaderSource(s, src); gl.compileShader(s);
    if (!gl.getShaderParameter(s, gl.COMPILE_STATUS)) throw new Error("compile: " + gl.getShaderInfoLog(s));
    gl.attachShader(p, s);
  }
  gl.linkProgram(p);
  if (!gl.getProgramParameter(p, gl.LINK_STATUS)) throw new Error("link: " + gl.getProgramInfoLog(p));
  return p;
}
function buffer(gl, target, data) { const b = gl.createBuffer(); gl.bindBuffer(target, b); gl.bufferData(target, data, gl.STATIC_DRAW); return b; }
function attrib(gl, p, name, buf, size) {
  const loc = gl.getAttribLocation(p, name); if (loc < 0) throw new Error("no attribute " + name);
  gl.bindBuffer(gl.ARRAY_BUFFER, buf); gl.enableVertexAttribArray(loc); gl.vertexAttribPointer(loc, size, gl.FLOAT, false, 0, 0);
  return loc;
}
"#;

#[test]
fn opt_in_default_off_security_gate() {
    let probe = r#"<canvas id=c width=32 height=32></canvas><canvas id=d width=32 height=32></canvas>"#;
    let mock = Arc::new(MockGpuBackend::new());
    let gpu = || Some(mock.clone() as Arc<dyn GpuBackend>);
    let answers = "(() => { const c = document.getElementById('c');
        return [c.getContext('webgl'), c.getContext('experimental-webgl'), c.getContext('webgl2'), c.getContext('webgpu')]
          .map(x => x === null).join() + '|' + typeof navigator.gpu + '|' + typeof WebGLRenderingContext + '|' + typeof GPUDevice; })()";

    // The default configuration has no 3D at all, and neither has Disabled with a GPU at hand.
    for config in [RuntimeConfig::default(), config(WebGpuPolicy::Disabled, gpu(), Some(Arc::default()))] {
        let mut tab = Tab::open(config, MockTransport::default(), &format!("{ORIGIN}/"), probe);
        assert_eq!(tab.eval(answers), "true,true,true,true|undefined|undefined|undefined", "default is off");
        assert_eq!(tab.notices(), (vec![], vec![]), "a disabled browser tells the chrome nothing");
        tab.assert_clean("default off");
    }
    assert!(mock.snapshot_record().created_devices.is_empty(), "no device was made while 3D is off");

    // Prompt per origin, not allowed: null, a navigator.gpu whose adapter is null, one notice per API.
    let store = Arc::new(Web3dPermissionStore::new());
    let prompt = RuntimeConfig { web_gpu_policy: WebGpuPolicy::PromptPerOrigin, gpu_backend: gpu(),
        web_3d_permissions: Some(store.clone()), ..RuntimeConfig::chromium_macos() };
    let mut tab = Tab::open(prompt.clone(), MockTransport::default(), &format!("{ORIGIN}/"), probe);
    tab.eval("navigator.gpu.requestAdapter().then(a => { window.adapter = a; window.asked = true; }); 1");
    tab.until("window.asked === true", 4, "requestAdapter settles");
    assert_eq!(tab.eval("String(window.adapter) + '|' + navigator.gpu.getPreferredCanvasFormat()"), "null|bgra8unorm");
    assert_eq!(tab.eval(answers), "true,true,true,true|object|undefined|undefined");
    assert_eq!(tab.eval(answers), "true,true,true,true|object|undefined|undefined", "asking again stays null");
    assert_eq!(tab.eval("[navigator.gpu instanceof GPU, navigator.gpu.wgslLanguageFeatures.size, navigator.gpu.wgslLanguageFeatures === navigator.gpu.wgslLanguageFeatures].join()"), "true,0,true");
    let (blocked, active) = tab.notices();
    assert_eq!(blocked, vec![Web3dApi::WebGpu, Web3dApi::WebGl1, Web3dApi::WebGl2], "one Web3dBlocked per API and document");
    assert!(active.is_empty());
    assert!(mock.snapshot_record().created_devices.is_empty(), "a blocked origin makes no device");
    tab.assert_clean("prompt, blocked");

    // The user allows the origin and the tab reloads: live contexts, Web3dActive.
    store.allow_origin(ORIGIN.to_string());
    tab.events.clear();
    tab.send(PageCommand::Reload);
    tab.idle();
    let live = tab.eval("(() => { const c = document.getElementById('c'), d = document.getElementById('d');
        window.gl = c.getContext('webgl2');
        window.lostEvents = 0;
        c.addEventListener('webglcontextlost', e => { window.lostEvents += e instanceof WebGLContextEvent && e instanceof Event; window.lostMessage = e.statusMessage; e.preventDefault(); });
        const b = gl.createBuffer(); gl.bindBuffer(gl.ARRAY_BUFFER, b); gl.bufferData(gl.ARRAY_BUFFER, 65536, gl.STATIC_DRAW);
        window.ctx = d.getContext('webgpu');
        navigator.gpu.requestAdapter().then(a => a.requestDevice()).then(dev => {
            window.device = dev; dev.lost.then(i => { window.deviceLost = i.reason + ':' + i.message; });
            window.storage = dev.createBuffer({ size: 4096, usage: GPUBufferUsage.STORAGE });
            ctx.configure({ device: dev, format: navigator.gpu.getPreferredCanvasFormat() });
        });
        return [gl instanceof WebGL2RenderingContext, c.getContext('webgl2') === gl, c.getContext('webgl') === null,
            c.getContext('2d') === null, ctx instanceof GPUCanvasContext].join(); })()");
    assert_eq!(live, "true,true,true,true,true", "an allowed origin gets live contexts");
    tab.until("window.device !== undefined", 6, "requestDevice resolves");
    assert_eq!(tab.eval("[device instanceof EventTarget, Object.getPrototypeOf(GPUDevice) === EventTarget].join()"), "true,true",
        "GPUDevice is an EventTarget");
    let (blocked, active) = tab.notices();
    assert!(blocked.is_empty(), "nothing blocked once allowed");
    assert!(active.contains(&Web3dApi::WebGl2) && active.contains(&Web3dApi::WebGpu), "Web3dActive for both: {active:?}");
    let stats = mock.stats_snapshot();
    assert!(stats.total_vram_bytes >= 65536 + 4096, "the page holds GPU memory: {stats:?}");
    assert_eq!(stats.total_contexts, 2);

    // Revoked: on the next turn every context is lost and the origin's GPU memory is freed.
    store.revoke_origin(ORIGIN);
    tab.events.clear();
    tab.frame();
    assert_eq!(tab.eval("[window.lostEvents, gl.isContextLost(), window.lostMessage.length > 0].join()"), "1,true,true",
        "webglcontextlost fired at once");
    tab.until("window.deviceLost !== undefined", 4, "device.lost resolves");
    assert!(tab.eval("window.deviceLost").contains("revoked") || tab.eval("window.deviceLost").contains("turned off"),
        "device.lost says why: {}", tab.eval("window.deviceLost"));
    let stats = mock.stats_snapshot();
    assert_eq!((stats.total_vram_bytes, stats.total_contexts), (0, 0), "VRAM back to zero: {stats:?}");
    assert!(mock.snapshot_record().destroyed_origins.iter().any(|o| o == ORIGIN));
    assert!(tab.events.iter().any(|e| matches!(e, RuntimeEvent::Resource(ResourceOp::RemoveCanvas { .. }))),
        "the renderer drops the lost canvases' frames");
    assert_eq!(tab.eval("gl.drawArrays(gl.TRIANGLES, 0, 3); gl.getError() === gl.CONTEXT_LOST_WEBGL || gl.getError() === 0"), "true",
        "a lost context swallows draws");
    tab.assert_clean("revoked");

    // A plain-http page may have WebGL but never WebGPU ([SecureContext]); an opaque origin never.
    let allow_all = config(WebGpuPolicy::AllowAll, gpu(), None);
    let mut http = Tab::open(allow_all, MockTransport::default(), "http://plain.test/", probe);
    assert_eq!(http.eval("[document.getElementById('c').getContext('webgl') !== null, typeof navigator.gpu].join()"), "true,undefined");
    store.allow_origin("null".to_string());
    let mut opaque = Tab::open(prompt, MockTransport::default(), "about:blank", probe);
    assert_eq!(opaque.eval("document.getElementById('c').getContext('webgl') === null"), "true", "an opaque origin is never allowed");
}


/// The recording mock GPU behind the real shader compiler: every program and module a page makes
/// is parsed, checked, hardened (loop fuel, index clamps) and emitted as Metal source by
/// `makepad_web_gpu_shader`, as on the host GPU, and its reflection is what the page sees.
struct Checked {
    mock: Arc<MockGpuBackend>,
    emitted: Arc<Mutex<Vec<String>>>,
}

struct CheckedDevice {
    inner: Box<dyn GpuDevice>,
    mock: Arc<MockGpuBackend>,
    emitted: Arc<Mutex<Vec<String>>>,
}

impl GpuBackend for Checked {
    fn adapter_info(&self) -> SanitizedAdapterInfo { self.mock.adapter_info() }
    fn limits(&self) -> GpuLimits { self.mock.limits() }
    fn create_device(&self, origin: &str, api: Web3dApi) -> Result<Box<dyn GpuDevice>, GpuError> {
        let inner = self.mock.create_device(origin, api)?;
        Ok(Box::new(CheckedDevice { inner, mock: self.mock.clone(), emitted: self.emitted.clone() }))
    }
    fn destroy_origin(&self, origin: &str) { self.mock.destroy_origin(origin) }
    fn stats_snapshot(&self) -> GpuServiceStats { self.mock.stats_snapshot() }
    fn surface_registry(&self) -> Option<Arc<dyn GpuSurfaceRegistry>> { self.mock.surface_registry() }
}

fn blob_text(blob: CompiledShaderBlob) -> String {
    match blob {
        CompiledShaderBlob::Text(text) => text,
        CompiledShaderBlob::SpirV(words) => format!("{} SPIR-V words", words.len()),
    }
}

impl GpuDevice for CheckedDevice {
    fn compile_webgl_program(&mut self, req: WebGlProgramCompileReq) -> Result<(GpuShaderId, WebGlProgramReflection), GpuError> {
        let compiled = compile_webgl_program(&req, ShaderTargetDialect::Msl, &ShaderCompileLimits::DEFAULT)?;
        // The engine's own programs (a clear drawn as a quad, the triangle that asks what the
        // device's pipelines support) are not the page's.
        if !req.vertex_source.contains("u_mpClearDepth") && !req.vertex_source.contains("gl_VertexID == 1 ? 1.0 : -1.0") { self.emitted.lock().unwrap().push(blob_text(compiled.blob)); }
        self.mock.set_next_webgl_reflection(Ok(compiled.reflection));
        self.inner.compile_webgl_program(req)
    }
    fn compile_wgsl_module(&mut self, source: &str) -> Result<(GpuShaderId, WgslModuleReflection), GpuError> {
        let compiled = compile_wgsl_module(source, None, &[], ShaderTargetDialect::Msl, &ShaderCompileLimits::DEFAULT)?;
        self.emitted.lock().unwrap().push(blob_text(compiled.blob));
        self.mock.set_next_wgsl_reflection(Ok(compiled.reflection));
        self.inner.compile_wgsl_module(source)
    }
    fn is_lost(&self) -> Option<&str> { self.inner.is_lost() }
    fn lose_context(&mut self, reason: &str) { self.inner.lose_context(reason) }
    fn limits(&self) -> GpuLimits { self.inner.limits() }
    fn create_canvas_surface(&mut self, desc: CanvasSurfaceDesc) -> Result<GpuSurfaceId, GpuError> { self.inner.create_canvas_surface(desc) }
    fn resize_canvas_surface(&mut self, id: GpuSurfaceId, w: u32, h: u32) -> Result<(), GpuError> { self.inner.resize_canvas_surface(id, w, h) }
    fn destroy_canvas_surface(&mut self, id: GpuSurfaceId) { self.inner.destroy_canvas_surface(id) }
    fn present_canvas(&mut self, id: GpuSurfaceId) -> Result<GpuCanvasSurface, GpuError> { self.inner.present_canvas(id) }
    fn readback_texture(&mut self, tex: ReadbackTarget, rect: [u32; 4]) -> Result<Vec<u8>, GpuError> { self.inner.readback_texture(tex, rect) }
    fn create_buffer(&mut self, desc: GpuBufferDesc) -> Result<GpuBufferId, GpuError> { self.inner.create_buffer(desc) }
    fn write_buffer(&mut self, id: GpuBufferId, offset: u64, data: &[u8]) -> Result<(), GpuError> { self.inner.write_buffer(id, offset, data) }
    fn read_buffer(&mut self, id: GpuBufferId, offset: u64, len: u64) -> Result<Vec<u8>, GpuError> { self.inner.read_buffer(id, offset, len) }
    fn copy_buffer(&mut self, s: GpuBufferId, so: u64, d: GpuBufferId, doff: u64, len: u64) -> Result<(), GpuError> { self.inner.copy_buffer(s, so, d, doff, len) }
    fn clear_buffer(&mut self, id: GpuBufferId, offset: u64, len: u64) -> Result<(), GpuError> { self.inner.clear_buffer(id, offset, len) }
    fn destroy_buffer(&mut self, id: GpuBufferId) { self.inner.destroy_buffer(id) }
    fn create_texture(&mut self, desc: GpuTextureDesc) -> Result<GpuTextureId, GpuError> { self.inner.create_texture(desc) }
    fn write_texture(&mut self, dst: GpuTextureWriteDst, data: &[u8], layout: GpuTexDataLayout) -> Result<(), GpuError> { self.inner.write_texture(dst, data, layout) }
    fn copy_texture(&mut self, op: GpuTextureCopyOp) -> Result<(), GpuError> { self.inner.copy_texture(op) }
    fn generate_mipmaps(&mut self, id: GpuTextureId) -> Result<(), GpuError> { self.inner.generate_mipmaps(id) }
    fn destroy_texture(&mut self, id: GpuTextureId) { self.inner.destroy_texture(id) }
    fn supports_canvas2d(&self) -> bool { self.inner.supports_canvas2d() }
    fn canvas2d_execute(&mut self, target: GpuSurfaceId, ops: &[GpuCanvas2dOp]) -> Result<(), GpuError> { self.inner.canvas2d_execute(target, ops) }
    fn upload_video_texture(&mut self, desc: VideoTextureUploadDesc) -> Result<(), GpuError> { self.inner.upload_video_texture(desc) }
    fn destroy_shader(&mut self, id: GpuShaderId) { self.inner.destroy_shader(id) }
    fn create_render_pipeline(&mut self, desc: GpuRenderPipelineDesc) -> Result<GpuRenderPipelineId, GpuError> { self.inner.create_render_pipeline(desc) }
    fn destroy_render_pipeline(&mut self, id: GpuRenderPipelineId) { self.inner.destroy_render_pipeline(id) }
    fn create_compute_pipeline(&mut self, desc: GpuComputePipelineDesc) -> Result<GpuComputePipelineId, GpuError> { self.inner.create_compute_pipeline(desc) }
    fn destroy_compute_pipeline(&mut self, id: GpuComputePipelineId) { self.inner.destroy_compute_pipeline(id) }
    fn submit(&mut self, commands: &[GpuCommand]) -> Result<(), GpuError> { self.inner.submit(commands) }
    fn poll(&mut self) -> Vec<GpuDeviceEvent> { self.inner.poll() }
}

struct Scene {
    tab: Tab,
    mock: Arc<MockGpuBackend>,
    emitted: Arc<Mutex<Vec<String>>>,
}

fn checked_tab(transport: MockTransport, html: &str) -> Scene {
    let mock = Arc::new(MockGpuBackend::new());
    let emitted = Arc::new(Mutex::new(Vec::new()));
    let backend: Arc<dyn GpuBackend> = Arc::new(Checked { mock: mock.clone(), emitted: emitted.clone() });
    let tab = Tab::open(config(WebGpuPolicy::AllowAll, Some(backend), None), transport, &format!("{ORIGIN}/"), html);
    Scene { tab, mock, emitted }
}

fn page(body: &str, script: &str) -> String {
    format!("<body style=\"margin:0\">{body}<script>{JS_MATH}{JS_LOAD}\n{script}</script></body>")
}

const JS_LOAD: &str = r#"
function load(src) { return new Promise((ok, no) => { const i = new Image(); i.onload = () => ok(i); i.onerror = () => no(new Error('load ' + src)); i.src = src; }); }
window.errs = []; window.frames = 0; window.r = {};
"#;

#[test]
fn repeated_sub_image_uploads_read_the_current_view() {
    let Scene { mut tab, mock, .. } = checked_tab(MockTransport::default(), "<canvas id=surface></canvas>");
    assert_eq!(tab.eval(r#"
        const gl = surface.getContext('webgl'), tex = gl.createTexture();
        const target = gl.TEXTURE_2D, pixels = new Uint8Array(12).subarray(4, 8);
        gl.bindTexture(target, tex);
        gl.texImage2D(target, 0, gl.RGBA, 1, 1, 0, gl.RGBA, gl.UNSIGNED_BYTE, null);
        gl.getError()
    "#), "0");
    let start = std::time::Instant::now();
    assert_eq!(tab.eval(r#"
        for (let i = 0; i < 2048; ++i) {
            pixels[0] = i;
            pixels[1] = i >> 8;
            pixels[3] = 255;
            gl.texSubImage2D(target, 0, 0, 0, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, pixels);
        }
        pixels.fill(0);
        gl.getError()
    "#), "0");
    println!("2048 texture updates: {:?}", start.elapsed());
    let writes = mock.snapshot_record().texture_writes;
    assert!(writes.len() >= 2048);
    for (i, update) in writes[writes.len()-2048..].iter().enumerate() {
        assert_eq!(update.data, [i as u8, (i >> 8) as u8, 0, 255]);
    }
}

#[test]
fn preserved_depth_only_presentation_leaves_color_transparent() {
    let html = page("<canvas id=c width=4 height=4></canvas>", r#"
const gl = document.getElementById('c').getContext('webgl2', { antialias: false, preserveDrawingBuffer: true });
gl.drawBuffers([gl.NONE]);
gl.clearDepth(0.25);
gl.clear(gl.DEPTH_BUFFER_BIT);
r.paint = function() {
  gl.drawBuffers([gl.BACK]);
  gl.enable(gl.SCISSOR_TEST);
  gl.scissor(0, 0, 1, 1);
  gl.clearColor(1, 0, 0, 1);
  gl.clear(gl.COLOR_BUFFER_BIT);
  r.first = [pixel(gl, 0, 0), pixel(gl, 3, 3)].join('|');
  return gl.getError();
};
r.check = function() {
  r.second = [pixel(gl, 0, 0), pixel(gl, 3, 3)].join('|');
  return gl.getError();
};
"#);
    let (mut tab, backend, rasters) = hal_tab(&html);
    tab.frame();
    let count = tab.gpu_frames().len();
    assert_ne!(count, 0);
    assert_eq!(tab.eval("r.paint()"), "0");
    tab.frame();
    assert!(tab.gpu_frames().len() > count);
    assert_eq!(tab.eval("r.check()"), "0");
    if rasters {
        assert_eq!(tab.eval("r.first"), "255,0,0,255|0,0,0,0");
        assert_eq!(tab.eval("r.second"), "255,0,0,255|0,0,0,0");
        println!("Verified preserved color after depth-only presentation on {}", backend.backend_name());
    }
}

#[test]
fn canvas_aspects_and_rejected_first_use_keep_independent_clear_state() {
    let html = page("<canvas id=c width=4 height=4></canvas>", r#"
const gl = document.getElementById('c').getContext('webgl2', { antialias: false, stencil: true });
const p = program(gl, `#version 300 es
in vec2 pos;
void main() { gl_Position = vec4(pos, 0.0, 1.0); }`, `#version 300 es
precision highp float; out vec4 o;
void main() { o = vec4(0., 1., 0., 1.); }`);
gl.useProgram(p);
attrib(gl, p, "pos", buffer(gl, gl.ARRAY_BUFFER, new Float32Array([-1,-1, 3,-1, -1,3])), 2);
function draw() { gl.drawArrays(gl.TRIANGLES, 0, 3); }
gl.drawBuffers([gl.NONE]);
gl.clearDepth(0.25);
gl.clearStencil(255);
gl.clear(gl.DEPTH_BUFFER_BIT | gl.STENCIL_BUFFER_BIT);
gl.drawBuffers([gl.BACK]);
gl.enable(gl.STENCIL_TEST);
gl.stencilFuncSeparate(gl.FRONT, gl.EQUAL, 256, 255);
gl.stencilFuncSeparate(gl.BACK, gl.EQUAL, 255, 255);
gl.enable(gl.DEPTH_TEST);
gl.depthFunc(gl.LESS);
draw();
r.below = pixel(gl, 2, 2).join();
gl.depthFunc(gl.GREATER);
draw();
r.above = pixel(gl, 2, 2).join();
r.canvas = gl.getError();
gl.bindFramebuffer(gl.FRAMEBUFFER, gl.createFramebuffer());
function attach(point, format) {
  const b = gl.createRenderbuffer();
  gl.bindRenderbuffer(gl.RENDERBUFFER, b);
  gl.renderbufferStorage(gl.RENDERBUFFER, format, 4, 4);
  gl.framebufferRenderbuffer(gl.FRAMEBUFFER, point, gl.RENDERBUFFER, b);
}
attach(gl.COLOR_ATTACHMENT0, gl.RGB8);
attach(gl.DEPTH_STENCIL_ATTACHMENT, gl.DEPTH24_STENCIL8);
gl.stencilFunc(gl.EQUAL, -1, 255);
gl.depthFunc(gl.LESS);
gl.clear(gl.DEPTH_BUFFER_BIT | gl.STENCIL_BUFFER_BIT);
draw(); draw(); gl.flush();
r.refused = gl.getError() === gl.OUT_OF_MEMORY;
draw(); gl.flush();
r.retry = pixel(gl, 2, 2).join();
r.error = gl.getError();
"#);
    let backend = Arc::new(HalGpuBackend::with_limits(GpuLimits { max_draws_per_frame: 1, ..GpuLimits::DEFAULT }));
    let config = config(WebGpuPolicy::AllowAll, Some(backend.clone() as Arc<dyn GpuBackend>), None);
    let mut tab = Tab::open(config, MockTransport::default(), &format!("{ORIGIN}/"), &html);
    assert_eq!(tab.eval("[r.canvas, r.refused, r.error].join()"), "0,true,0");
    if backend.backend_name() != "hal-headless" {
        assert_eq!(tab.eval("[r.below, r.above, r.retry].join('|')"), "0,0,0,0|0,255,0,255|0,255,0,255");
        println!("Verified independent canvas aspects and first-use retry on {}", backend.backend_name());
    }
}

#[test]
fn packed_stencil_first_use_and_deferred_draws_preserve_pixels() {
    let html = page("<canvas id=c width=4 height=4></canvas>", r#"
const gl = document.getElementById('c').getContext('webgl2', { antialias: false });
const p = program(gl, `#version 300 es
layout(location = 3) in vec2 pos;
void main() { gl_Position = vec4(pos, 0.0, 1.0); }`, `#version 300 es
precision highp float; uniform vec4 color; out vec4 o;
void main() { o = color; }`);
gl.useProgram(p);
attrib(gl, p, "pos", buffer(gl, gl.ARRAY_BUFFER, new Float32Array([-1,-1, 3,-1, -1,3])), 2);
gl.bindFramebuffer(gl.FRAMEBUFFER, gl.createFramebuffer());
function attach(point, storage) { gl.framebufferRenderbuffer(gl.FRAMEBUFFER, point, gl.RENDERBUFFER, storage); }
function make(format) {
  const b = gl.createRenderbuffer();
  gl.bindRenderbuffer(gl.RENDERBUFFER, b);
  gl.renderbufferStorage(gl.RENDERBUFFER, format, 4, 4);
  return b;
}
attach(gl.COLOR_ATTACHMENT0, make(gl.RGBA8));
const packed = make(gl.DEPTH24_STENCIL8);
attach(gl.STENCIL_ATTACHMENT, packed);
gl.clearDepth(0.25); gl.clearStencil(7);
gl.clear(gl.DEPTH_BUFFER_BIT | gl.STENCIL_BUFFER_BIT);
attach(gl.DEPTH_ATTACHMENT, packed);
gl.enable(gl.STENCIL_TEST); gl.stencilFunc(gl.EQUAL, 7, 255);
gl.enable(gl.DEPTH_TEST); gl.depthFunc(gl.LESS);
gl.enable(gl.SCISSOR_TEST);
const loc = gl.getUniformLocation(p, "color");
const v = new Float32Array(6).subarray(1, 5);
function draw(x, channel) {
  v.fill(0); v[channel] = v[3] = 1;
  gl.uniform4fv(loc, v); v.fill(0);
  gl.scissor(x, 0, 1, 4);
  gl.drawArrays(gl.TRIANGLES, 0, 3);
}
draw(0, 0);
gl.enable(gl.BLEND);
draw(1, 1);
gl.flush();
draw(2, 2);
gl.deleteProgram(p); gl.useProgram(null);
r.colors = [0, 1, 2].map(x => pixel(gl, x, 2)).join('|');
r.error = gl.getError();
"#);
    let (mut tab, backend, rasters) = hal_tab(&html);
    tab.frame();
    tab.assert_clean("packed depth and stencil");
    assert_eq!(tab.eval("r.error"), "0");
    if rasters {
        assert_eq!(tab.eval("r.colors"), "255,0,0,255|0,255,0,255|0,0,255,255");
        println!("Verified deferred draws with packed depth and stencil on {}", backend.backend_name());
    }
}

#[test]
fn svg_image_metrics_and_texture_uploads_follow_their_dimensions() {
    let html = r#"<canvas id="surface"></canvas><script>
        var plain = new Image(), sized = new Image();
        function imageSource(attrs) {
            return 'data:image/svg+xml,' + encodeURIComponent("<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 2 2' "
                + attrs + "><rect width='2' height='2' fill='red'/></svg>");
        }
        plain.src = imageSource(''); sized.src = imageSource("width='2' height='2'");
        </script>"#;
    let Scene { mut tab, mock, .. } = checked_tab(MockTransport::default(), html);
    assert_eq!(tab.eval("[plain.complete,plain.naturalWidth,plain.naturalHeight,plain.width,plain.height].join()"), "true,150,150,150,150");
    assert_eq!(tab.eval("plain.width=4;plain.height=3;[plain.naturalWidth,plain.naturalHeight,plain.width,plain.height].join()"), "150,150,4,3");
    assert_eq!(tab.eval(r#"
        const gl = surface.getContext('webgl'), tex = gl.createTexture();
        gl.bindTexture(gl.TEXTURE_2D, tex);
        function upload() {gl.texImage2D(gl.TEXTURE_2D,0,gl.RGBA,gl.RGBA,gl.UNSIGNED_BYTE,sized);return gl.getError()}
        var errors = [upload()]; sized.width = sized.height = 4; errors.push(upload());
        sized.removeAttribute('width');sized.removeAttribute('height');errors.push(upload());
        errors.join()
    "#), "0,0,0");
    let writes = mock.snapshot_record().texture_writes;
    let reds: Vec<_> = writes.iter().filter(|w| w.data.starts_with(&[255,0,0,255])).map(|w| w.data.len()).collect();
    assert_eq!(reds, [2*2*4,4*4*4,2*2*4]);
}

/// Every command recorded inside render passes, in order.
fn pass_cmds(rec: &MockGpuRecord) -> Vec<GpuRenderPassCmd> {
    rec.submitted_commands.iter().flat_map(|c| match c {
        GpuCommand::RenderPass { commands, .. } => commands.clone(),
        _ => Vec::new(),
    }).collect()
}

/// How many draws had this shape: (indexed, element count, instance count).
fn count_draws(rec: &MockGpuRecord, indexed: bool, count: u32, instances: u32) -> usize {
    pass_cmds(rec).iter().filter(|c| match c {
        GpuRenderPassCmd::Draw { vertex_count, instance_count, .. } => !indexed && *vertex_count == count && *instance_count == instances,
        GpuRenderPassCmd::DrawIndexed { index_count, instance_count, .. } => indexed && *index_count == count && *instance_count == instances,
        _ => false,
    }).count()
}

fn additive(p: &GpuRenderPipelineDesc) -> bool {
    p.color_targets.iter().flatten().any(|t| t.blend.is_some_and(|b| (b.color.src_factor, b.color.dst_factor) == (GpuBlendFactor::SrcAlpha, GpuBlendFactor::One)))
}

#[test]
fn canvas_compositing_css_and_to_data_url() {
    let html = page(r#"<div id=wrap style="position:absolute;left:40px;top:30px;width:128px;height:64px;transform:rotate(15deg);border-radius:16px;overflow:hidden;opacity:0.85">
<canvas id=c width=64 height=32 style="display:block;width:128px;height:64px"></canvas></div>
<div id=over style="position:absolute;left:60px;top:40px;width:50px;height:20px;background:#0000ff;z-index:10"></div>
<canvas id=two width=64 height=32></canvas>"#, r#"
const gl = document.getElementById('c').getContext('webgl', { preserveDrawingBuffer: true, antialias: false });
gl.clearColor(1, 0.2, 0, 1); gl.clear(gl.COLOR_BUFFER_BIT);
r.err = gl.getError();
"#);
    let (mut tab, backend, rasters) = hal_tab(&html);
    tab.frame();
    tab.eval("(async () => {
        const c = document.getElementById('c'), two = document.getElementById('two'), x = two.getContext('2d');
        const at = (px, py) => Array.from(x.getImageData(px, py, 1, 1).data).join();
        const url = c.toDataURL(); r.step = 'url';
        r.prefix = url.slice(0, 22); r.jpeg = c.toDataURL('image/jpeg').slice(0, 22);
        const zero = document.createElement('canvas'); zero.width = 0; r.zero = zero.toDataURL();
        const shot = await load(url); r.step = 'loaded';
        x.drawImage(shot, 0, 0); r.png = [at(5, 2), at(5, 30)]; r.step = 'png';
        x.clearRect(0, 0, 64, 32); x.drawImage(c, 0, 0); r.draw = [at(5, 2), at(5, 30)];
        r.twoD = two.toDataURL().slice(0, 22);
        const flat = document.createElement('canvas'); flat.width = flat.height = 0;
        const g0 = flat.getContext('webgl'); g0.clear(g0.COLOR_BUFFER_BIT); r.flat = g0.getError();
        const half = document.createElement('canvas'); half.width = half.height = 2;
        const gh = half.getContext('webgl', { preserveDrawingBuffer: true });
        gh.clearColor(0.25, 0, 0, 0.5); gh.clear(gh.COLOR_BUFFER_BIT);
        x.globalCompositeOperation = 'copy'; x.drawImage(half, 0, 0);
        const px = x.getImageData(0, 0, 1, 1).data; r.straight = [Math.abs(px[0] - 128) < 4, px[1], px[2], Math.abs(px[3] - 128) < 2, at(5, 30)].join();
        r.done = true; })(); 1");
    tab.until("r.done === true", 10, "toDataURL and drawImage settle");
    tab.assert_clean("compositing");
    assert_eq!(tab.eval("[r.err, r.prefix, r.jpeg, r.zero, r.twoD].join('|')"),
        "0|data:image/png;base64,|data:image/png;base64,|data:,|data:image/png;base64,", "toDataURL is always a PNG");

    // The frame crosses to the renderer as a GPU picture: shared in place on a GPU that shares.
    let frames = tab.gpu_frames();
    let (handle, backing, w, h) = frames.iter().find(|(_, _, w, h)| (*w, *h) == (64, 32)).cloned()
        .expect("a PutCanvasGpu for the 64x32 WebGL canvas");
    assert_eq!((w, h), (64, 32), "the frame has the drawing buffer's size");
    if backend.backend_name() == "hal-metal" {
        assert!(matches!(backing, GpuCanvasBacking::SharedNative { handle: 1.., .. }), "zero-copy on Metal: {backing:?}");
    }

    // The canvas draws inside its transform, opacity and rounded clip, under the z-index overlay.
    let list = tab.events.iter().rev().find_map(|e| match e { RuntimeEvent::Page(PageEvent::Frame(l)) => Some(l.clone()), _ => None }).expect("a frame");
    let at = list.items.iter().position(|i| matches!(i, DisplayItem::DrawCanvas { canvas, .. } if canvas.0 == handle)).expect("DrawCanvas of the 3D canvas");
    let mut stack = Vec::new();
    for item in &list.items[..at] {
        match item {
            DisplayItem::PushTransform(_) => stack.push("transform"),
            DisplayItem::PushOpacity(o) => stack.push(if (o - 0.85).abs() < 0.01 { "opacity" } else { "other" }),
            DisplayItem::PushClip { radii, .. } => stack.push(if radii.tl > 0.0 { "rounded" } else { "clip" }),
            DisplayItem::PopTransform | DisplayItem::PopOpacity | DisplayItem::PopClip => { stack.pop(); }
            _ => {}
        }
    }
    for want in ["transform", "opacity", "rounded"] {
        assert!(stack.contains(&want), "the canvas draws inside its CSS {want}: {stack:?}");
    }
    let blue = Color::rgba(0, 0, 255, 255);
    let overlay = list.items.iter().position(|i| matches!(i, DisplayItem::FillRect { color, .. } if *color == blue)).expect("the overlay");
    assert!(overlay > at, "the z-index overlay paints over the canvas");

    if !rasters { return; }
    // Exact colour through each read-back path: no channel swap between RGBA and the BGRA canvas.
    assert_eq!(tab.eval("r.png.join('|')"), "255,51,0,255|255,51,0,255", "the PNG keeps the canvas's colour");
    assert_eq!(tab.eval("r.draw.join('|')"), "255,51,0,255|255,51,0,255", "drawImage(webglCanvas) keeps the canvas's colour");
    assert_eq!(tab.eval("r.flat"), "0", "a canvas with no area still gets a drawing buffer");
    assert_eq!(tab.eval("r.straight"), "true,0,0,true,0,0,0,0", "a premultiplied canvas draws as straight alpha; `copy` empties the rest");
}

#[test]
fn webgl1_spinning_lit_cube_e2e() {
    let html = page("<canvas id=c width=64 height=64></canvas>", r#"
const gl = document.getElementById('c').getContext('webgl', { antialias: false });
const lit = program(gl, `
attribute vec3 aPos; attribute vec3 aNormal; attribute vec2 aUv;
uniform mat4 uMvp; uniform mat3 uNormalMat;
varying vec3 vNormal; varying vec2 vUv;
void main() { vNormal = uNormalMat * aNormal; vUv = aUv; gl_Position = uMvp * vec4(aPos, 1.0); }`, `
precision mediump float;
varying vec3 vNormal; varying vec2 vUv;
uniform sampler2D uTex; uniform vec3 uLight;
void main() {
  float diffuse = max(dot(normalize(vNormal), normalize(uLight)), 0.0);
  gl_FragColor = vec4(texture2D(uTex, vUv).rgb * (0.3 + 0.7 * diffuse), 1.0);
}`);
const flat = program(gl, `attribute vec3 aPos; void main() { gl_Position = vec4(aPos, 1.0); }`,
  `precision mediump float; uniform vec4 uColor; void main() { gl_FragColor = uColor; }`);
const geo = cube();
const bufs = { pos: buffer(gl, gl.ARRAY_BUFFER, geo.pos), nrm: buffer(gl, gl.ARRAY_BUFFER, geo.nrm),
  uv: buffer(gl, gl.ARRAY_BUFFER, geo.uv), idx: buffer(gl, gl.ELEMENT_ARRAY_BUFFER, geo.idx) };
const nearQuad = buffer(gl, gl.ARRAY_BUFFER, new Float32Array([-1,-1,0.2, 1,-1,0.2, 1,1,0.2, -1,-1,0.2, 1,1,0.2, -1,1,0.2]));
const farQuad = buffer(gl, gl.ARRAY_BUFFER, new Float32Array([-1,-1,0.6, 1,-1,0.6, 1,1,0.6, -1,-1,0.6, 1,1,0.6, -1,1,0.6]));
const tex = gl.createTexture();
gl.bindTexture(gl.TEXTURE_2D, tex);
gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, 2, 2, 0, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array([255,128,0,255, 255,128,0,255, 255,128,0,255, 255,128,0,255]));
gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
function chk(tag) { const e = gl.getError(); if (e) errs.push(tag + ':' + e); }
function draw() {
  gl.viewport(0, 0, 64, 64);
  gl.clearColor(0.1, 0.2, 0.3, 1); gl.enable(gl.DEPTH_TEST); gl.depthFunc(gl.LESS); gl.enable(gl.CULL_FACE);
  gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT);
  gl.useProgram(lit);
  const model = M.mul(M.rotY(0.6 + frames * 0.05), M.rotX(0.5));
  const mvp = M.mul(M.persp(Math.PI / 3, 1, 0.1, 10), M.mul(M.trans(0, 0, -2.2), model));
  gl.uniformMatrix4fv(gl.getUniformLocation(lit, 'uMvp'), false, new Float32Array(mvp));
  gl.uniformMatrix3fv(gl.getUniformLocation(lit, 'uNormalMat'), false, new Float32Array(M.normal3(model)));
  gl.uniform3f(gl.getUniformLocation(lit, 'uLight'), 0.3, 0.5, 1.0);
  gl.activeTexture(gl.TEXTURE0); gl.bindTexture(gl.TEXTURE_2D, tex); gl.uniform1i(gl.getUniformLocation(lit, 'uTex'), 0);
  attrib(gl, lit, 'aPos', bufs.pos, 3); attrib(gl, lit, 'aNormal', bufs.nrm, 3); attrib(gl, lit, 'aUv', bufs.uv, 2);
  gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, bufs.idx);
  gl.drawElements(gl.TRIANGLES, geo.idx.length, gl.UNSIGNED_SHORT, 0);
  chk('cube');
  // Depth occlusion in a scissored corner: the near quad, drawn first, keeps the far one out.
  gl.disable(gl.CULL_FACE); gl.useProgram(flat); gl.enable(gl.SCISSOR_TEST); gl.scissor(0, 0, 12, 12);
  for (let i = 1; i < 8; i++) gl.disableVertexAttribArray(i);
  for (const [buf, color] of [[nearQuad, [1, 0, 0, 1]], [farQuad, [0, 1, 0, 1]]]) {
    attrib(gl, flat, 'aPos', buf, 3); gl.uniform4fv(gl.getUniformLocation(flat, 'uColor'), color);
    gl.drawArrays(gl.TRIANGLES, 0, 6);
  }
  gl.disable(gl.SCISSOR_TEST);
  chk('quads');
  frames++;
  if (frames < 4) requestAnimationFrame(draw);
}
requestAnimationFrame(draw);
"#);
    let Scene { mut tab, mock, emitted } = checked_tab(MockTransport::default(), &html);
    tab.until("frames >= 4", 12, "the cube spins four frames");
    tab.assert_clean("webgl1 cube");
    assert_eq!(tab.eval("errs.join()"), "", "no GL error");
    assert_eq!(tab.notices().1, vec![Web3dApi::WebGl1]);
    assert_eq!(emitted.lock().unwrap().len(), 2, "both programs went through the shader compiler");
    let rec = mock.snapshot_record();
    assert_eq!(count_draws(&rec, true, 36, 1), 4, "one indexed cube draw per frame");
    assert_eq!(count_draws(&rec, false, 6, 1), 8, "two occlusion quads per frame");
    let cmds = pass_cmds(&rec);
    assert!(cmds.iter().any(|c| matches!(c, GpuRenderPassCmd::SetScissorRect { width: 12, height: 12, .. })), "the corner is scissored");
    assert!(rec.render_pipelines.iter().any(|p| p.cull_mode == GpuCullMode::Back
        && p.depth_stencil.as_ref().is_some_and(|d| d.depth_compare == GpuCompareFunction::Less && d.depth_write_enabled)),
        "the cube is depth-tested and back-face culled");
    assert!(rec.texture_writes.iter().any(|w| w.data == [255, 128, 0, 255].repeat(4)), "the texture reached the GPU");
    let frames = tab.gpu_frames();
    assert!(frames.len() >= 4 && frames.iter().all(|f| (f.2, f.3) == (64, 64)), "one 64x64 PutCanvasGpu per drawn frame: {}", frames.len());
}

/// Three.js WebGLRenderer prefixes (WebGL 2): its ES 1.00-style bodies run as ES 3.00.
const THREE_VS: &str = "#version 300 es\nprecision highp float;\nprecision highp int;\n#define HIGH_PRECISION\n#define attribute in\n#define varying out\n#define texture2D texture\n";
const THREE_FS: &str = "#version 300 es\nprecision highp float;\nprecision highp int;\nprecision highp sampler2DShadow;\n#define HIGH_PRECISION\n#define varying in\nlayout(location = 0) out highp vec4 pc_fragColor;\nlayout(location = 1) out highp vec4 gNormal;\n#define gl_FragColor pc_fragColor\n#define texture2D texture\n#define saturate( a ) clamp( a, 0.0, 1.0 )\n";

const PBR_VS: &str = include_str!("web3d_fixtures/three_pbr.vert");

const PBR_FS: &str = include_str!("web3d_fixtures/three_pbr.frag");

const WEBGL2_SCENE: &str = include_str!("web3d_fixtures/three_webgl2_scenes.js");

#[test]
fn webgl2_threejs_pbr_shadows_particles_e2e() {
    let consts = format!("const THREE_VS = {:?}, THREE_FS = {:?}, PBR_VS = {:?}, PBR_FS = {:?};", THREE_VS, THREE_FS, PBR_VS, PBR_FS);
    let html = page("<canvas id=c width=96 height=64></canvas>", &format!("{consts}\n{WEBGL2_SCENE}"));
    let Scene { mut tab, mock, emitted } = checked_tab(MockTransport::default(), &html);
    tab.until("frames >= 3", 10, "three frames of the four-scene page");
    tab.assert_clean("webgl2 three.js scenes");
    assert_eq!(tab.eval("errs.join()"), "", "no GL error");
    assert_eq!(tab.eval("[r.shadowComplete, r.gComplete].join()"), "true,true", "both render targets are complete");
    assert_eq!(tab.notices().1, vec![Web3dApi::WebGl2]);
    assert_eq!(emitted.lock().unwrap().len(), 5, "every program went through the shader compiler");
    let rec = mock.snapshot_record();
    let sphere = 24 * 16 * 6;
    assert_eq!(count_draws(&rec, true, sphere, 1), 6, "the sphere into the shadow map and the G-buffer, each frame");
    assert_eq!(count_draws(&rec, true, 36, 1000), 3, "one instanced draw of 1000 cubes per frame");
    assert_eq!(count_draws(&rec, false, 300, 1), 3, "the points cloud each frame");
    assert_eq!(count_draws(&rec, false, 3, 1), 3, "the tone-mapping triangle each frame");
    let ps = &rec.render_pipelines;
    assert!(ps.iter().any(|p| p.color_targets.is_empty() && p.depth_stencil.as_ref().is_some_and(|d| d.depth_bias != 0 || d.depth_bias_slope_scale != 0.0)),
        "a depth-only shadow pipeline with polygon-offset bias");
    assert!(ps.iter().any(|p| p.color_targets.len() == 2), "an MRT pipeline writing both G-buffer targets");
    assert!(ps.iter().any(|p| p.topology == GpuPrimitiveTopology::PointList && additive(p)
        && p.depth_stencil.as_ref().is_some_and(|d| !d.depth_write_enabled)), "additive points without depth writes");
    let passes: Vec<(usize, bool)> = rec.submitted_commands.iter().filter_map(|c| match c {
        GpuCommand::RenderPass { color_attachments, depth_stencil_attachment, .. } => Some((color_attachments.len(), depth_stencil_attachment.is_some())),
        _ => None,
    }).collect();
    assert!(passes.contains(&(0, true)) && passes.contains(&(2, true)) && passes.iter().any(|p| p.0 == 1),
        "shadow, G-buffer and tone-mapping passes: {passes:?}");
    assert!(!rec.mipmap_generations.is_empty(), "the environment cube has mips");
    let frames = tab.gpu_frames();
    assert!(frames.len() >= 3 && frames.iter().all(|f| (f.2, f.3) == (96, 64)), "one PutCanvasGpu per frame: {}", frames.len());
}

const WGSL_PBR: &str = include_str!("web3d_fixtures/three_webgpu_pbr.wgsl");

const WGSL_COMPUTE: &str = include_str!("web3d_fixtures/three_webgpu_particles.wgsl");

const WGSL_SPRITES: &str = include_str!("web3d_fixtures/three_webgpu_sprites.wgsl");

const WEBGPU_SCENE: &str = include_str!("web3d_fixtures/three_webgpu_scene.js");

#[test]
fn webgpu_threejs_renderer_and_compute_e2e() {
    let consts = format!("const WGSL_PBR = {:?}, WGSL_COMPUTE = {:?}, WGSL_SPRITES = {:?};", WGSL_PBR, WGSL_COMPUTE, WGSL_SPRITES);
    let html = page("<canvas id=g width=64 height=64></canvas>", &format!("{consts}\n{WEBGPU_SCENE}"));
    let Scene { mut tab, mock, emitted } = checked_tab(MockTransport::default(), &html);
    tab.until("r.mapped !== undefined || errs.length > 0", 16, "three frames and the particle read-back");
    tab.assert_clean("webgpu three.js scene");
    assert_eq!(tab.eval("errs.join() + '|' + r.scope + '|' + r.mapped"), "|none|8000", "no validation error; the particles map back");
    assert_eq!(tab.notices().1, vec![Web3dApi::WebGpu]);
    assert_eq!(emitted.lock().unwrap().len(), 3, "every module went through the shader compiler");
    let rec = mock.snapshot_record();
    assert!(rec.compute_pipelines.iter().any(|p| p.entry_point == "main"), "the particle update pipeline");
    let dispatches = rec.submitted_commands.iter().flat_map(|c| match c { GpuCommand::ComputePass { commands, .. } => commands.clone(), _ => Vec::new() })
        .filter(|c| *c == GpuComputePassCmd::DispatchWorkgroups { x: 16, y: 1, z: 1 }).count();
    assert_eq!(dispatches, 3, "one 16-workgroup dispatch per frame");
    assert_eq!(count_draws(&rec, true, 36, 1), 3, "the PBR cube each frame");
    assert_eq!(count_draws(&rec, false, 6, 1000), 3, "1000 vertex-pulled sprites each frame");
    assert!(rec.render_pipelines.iter().any(|p| p.cull_mode == GpuCullMode::Back && p.vertex_buffers.len() == 1
        && p.depth_stencil.as_ref().is_some_and(|d| d.depth_compare == GpuCompareFunction::Less && d.depth_write_enabled)), "the PBR pipeline");
    assert!(rec.render_pipelines.iter().any(|p| additive(p) && p.vertex_buffers.is_empty()), "the additive sprite pipeline pulls its vertices");
    let frames = tab.gpu_frames();
    assert!(frames.len() >= 3 && frames.iter().all(|f| (f.2, f.3) == (64, 64)), "one PutCanvasGpu per frame: {}", frames.len());
}

const ADVERSARIAL: &str = r#"
const gl = document.getElementById('a').getContext('webgl2', { preserveDrawingBuffer: true });
// A fragment shader that never ends on its own: loop fuel bounds it.
const spin = program(gl, `#version 300 es
void main() { vec2 p = vec2( float( ( gl_VertexID << 1 ) & 2 ), float( gl_VertexID & 2 ) ); gl_Position = vec4( p * 2.0 - 1.0, 0.0, 1.0 ); }`, `#version 300 es
precision highp float; uniform float seed; out vec4 o;
void main() { float acc = seed; while ( true ) { acc = fract( acc * 1.37 + 0.11 ); if ( acc < - 1.0 ) break; } o = vec4( acc, 0.0, 0.0, 1.0 ); }`);
gl.useProgram(spin); gl.drawArrays(gl.TRIANGLES, 0, 3);
r.spin = [gl.getError(), gl.isContextLost()].join();
gl.clearColor(0, 1, 0, 1); gl.clear(gl.COLOR_BUFFER_BIT); r.after = pixel(gl, 1, 1).join();
"#;

const ADVERSARIAL_MOCK: &str = r#"
// Out-of-range indices and array indexing.
const tri = program(gl, `#version 300 es
in vec2 pos; uniform float u[4]; uniform int idx; void main() { gl_Position = vec4( pos, u[idx], 1.0 ); }`, `#version 300 es
precision highp float; out vec4 o; void main() { o = vec4( 1.0 ); }`);
gl.useProgram(tri);
attrib(gl, tri, 'pos', buffer(gl, gl.ARRAY_BUFFER, new Float32Array([0, 0, 1, 0, 0, 1])), 2);
gl.uniform1i(gl.getUniformLocation(tri, 'idx'), 1000000);
buffer(gl, gl.ELEMENT_ARRAY_BUFFER, new Uint32Array([0, 1, 999999]));
gl.drawElements(gl.TRIANGLES, 3, gl.UNSIGNED_INT, 0); r.oobIndex = gl.getError();
gl.drawElements(gl.TRIANGLES, 300, gl.UNSIGNED_INT, 0); r.oobRange = gl.getError();
gl.drawArrays(gl.TRIANGLES, 0, 3); r.inRange = gl.getError();
(async () => {
  const device = await (await navigator.gpu.requestAdapter()).requestDevice();
  device.pushErrorScope('validation');
  const pipe = device.createComputePipeline({ layout: 'auto', compute: { entryPoint: 'main', module: device.createShaderModule({ code: `
@group(0) @binding(0) var<storage, read_write> data: array<f32>;
@compute @workgroup_size(64) fn main(@builtin(global_invocation_id) id: vec3<u32>) {
  var x = f32(id.x);
  loop { x = fract(x * 1.37 + 0.11); if (x < -1.0) { break; } }
  data[id.x + 1000000u] = x;
}` }) } });
  const data = device.createBuffer({ size: 256, usage: GPUBufferUsage.STORAGE });
  const enc = device.createCommandEncoder(), pass = enc.beginComputePass();
  pass.setPipeline(pipe); pass.setBindGroup(0, device.createBindGroup({ layout: pipe.getBindGroupLayout(0), entries: [{ binding: 0, resource: { buffer: data } }] }));
  pass.dispatchWorkgroups(1); pass.end(); device.queue.submit([enc.finish()]);
  const scope = await device.popErrorScope(); r.wgsl = scope === null ? 'none' : scope.message;
  // Pictures from another origin never reach a GPU texture.
  const same = await load('/tex.png'), other = await load('https://cdn.other.test/tex.png');
  gl.bindTexture(gl.TEXTURE_2D, gl.createTexture());
  gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, same); r.sameOrigin = gl.getError();
  try { gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, other); r.crossOrigin = 'uploaded'; } catch (e) { r.crossOrigin = e.name; }
  const tex = device.createTexture({ size: [1, 1], format: 'rgba8unorm', usage: GPUTextureUsage.COPY_DST | GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.RENDER_ATTACHMENT });
  device.queue.copyExternalImageToTexture({ source: same }, { texture: tex }, [1, 1]); r.wgpuSame = 'copied';
  try { device.queue.copyExternalImageToTexture({ source: other }, { texture: tex }, [1, 1]); r.wgpuCross = 'copied'; } catch (e) { r.wgpuCross = e.name; }
  // A refused upload brings no foreign pixel in, so the canvas stays clean and still exports
  // (WebGL's origin-clean conformance test asks exactly this).
  try { document.getElementById('a').toDataURL(); r.exported = 'exported'; } catch (e) { r.exported = e.name; }
  r.done = true;
})().catch(e => errs.push('threw: ' + e.message));
"#;

/// A 1x1 opaque red PNG.
const RED_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==";

#[test]
fn adversarial_security_suite() {
    // On the host GPU: the endless shader returns, the context lives on and still draws. Metal
    // only for now: Vulkan builds no web pipeline until gpu_core gives the HAL its SPIR-V header.
    let (mut tab, backend, _) = hal_tab(&page("<canvas id=a width=8 height=8></canvas>", ADVERSARIAL));
    if backend.backend_name() == "hal-metal" {
        tab.assert_clean("endless shader on the host GPU");
        assert_eq!(tab.eval("r.spin + '|' + r.after"), "0,false|0,255,0,255", "loop fuel ended the shader; the GPU survived");
    }

    let png = makepad_base64::base64_decode(RED_PNG.as_bytes()).expect("the test PNG");
    let mut transport = MockTransport::default();
    for url in [format!("{ORIGIN}/tex.png"), "https://cdn.other.test/tex.png".to_string()] {
        let mut response = RawHttpResponse::new(200, png.clone());
        response.headers.push(("content-type".into(), "image/png".into()));
        transport.insert("GET", &Url::parse(&url).unwrap(), response);
    }
    let html = page("<canvas id=a width=8 height=8></canvas>", &format!("{ADVERSARIAL}\n{ADVERSARIAL_MOCK}"));
    let Scene { mut tab, mock, emitted } = checked_tab(transport, &html);
    tab.until("r.done === true || errs.length > 0", 12, "the adversarial page settles");
    assert_eq!(tab.eval("errs.join()"), "", "the page ran to its end");
    {
        let emitted = emitted.lock().unwrap();
        assert!(emitted.len() >= 3, "the shaders compiled: {}", emitted.len());
        assert!(emitted[0].contains("_mp_iter"), "the endless GLSL loop carries fuel");
        assert!(emitted[1].contains("min("), "the uniform array index is clamped");
        assert!(emitted[2].contains("_mp_iter") && emitted[2].contains("min("), "the WGSL loop has fuel and the storage write is clamped");
    }
    assert_eq!(tab.eval("[r.spin, r.oobIndex === 0 || r.oobIndex === gl.INVALID_OPERATION, r.oobRange === gl.INVALID_OPERATION, r.inRange].join()"),
        "0,false,true,true,0", "out-of-range draws are refused or clamped, in-range ones draw");
    assert_eq!(tab.eval("[r.wgsl, r.sameOrigin, r.crossOrigin, r.wgpuSame, r.wgpuCross, r.exported].join()"),
        "none,0,SecurityError,copied,SecurityError,exported", "cross-origin pictures are refused; the canvas they never reached still exports");
    assert!(mock.stats_snapshot().total_contexts > 0);

    // Twenty contexts on one origin: the oldest are lost and the live count stays capped. A lost
    // context keeps its GPU objects until the page lets go of it; the next document frees them all.
    let make = |n: usize| format!("for (let i = 0; i < {n}; i++) {{ const c = document.createElement('canvas'); c.width = c.height = 16;
        document.body.appendChild(c); c.addEventListener('webglcontextlost', () => window.lost++);
        const g = c.getContext('webgl'); g.bindBuffer(g.ARRAY_BUFFER, g.createBuffer()); g.bufferData(g.ARRAY_BUFFER, 4096, g.STATIC_DRAW); ctxs.push(g); }} ctxs.length");
    tab.eval("window.lost = 0; window.ctxs = []; 0");
    tab.eval(&make(4));
    tab.frame();
    let capped = mock.stats_snapshot().total_contexts;
    tab.eval(&make(16));
    tab.frame();
    let cap = GpuLimits::DEFAULT.max_contexts_per_origin;
    assert_eq!((capped, mock.stats_snapshot().total_contexts), (cap, cap), "contexts per origin are capped");
    assert_eq!(tab.eval("[lost, ctxs.slice(0, 16).every(g => g.isContextLost()), ctxs.slice(16).every(g => !g.isContextLost())].join()"),
        "16,true,true", "the oldest contexts were lost, the newest live");
    tab.send(PageCommand::LoadHtml { base_url: format!("{ORIGIN}/next"), html: "<p>next</p>".into() });
    tab.idle();
    let freed = mock.stats_snapshot();
    assert_eq!((freed.total_contexts, freed.total_vram_bytes), (0, 0), "the next document frees every context and its GPU memory");
}

/// `WEBGL_lose_context.restoreContext()` brings back only a context whose `webglcontextlost`
/// handler prevented the default, on a canvas element and on an `OffscreenCanvas` alike, and
/// only on a later turn.
#[test]
fn a_lost_context_restores_only_when_the_event_was_prevented() {
    let html = page("<canvas id=kept width=4 height=4></canvas><canvas id=dropped width=4 height=4></canvas>", r#"
const watch = (canvas, prevent) => {
    const gl = canvas.getContext('webgl'), ext = gl.getExtension('WEBGL_lose_context');
    const s = { gl, ext, lost: 0, restored: 0 };
    canvas.addEventListener('webglcontextlost', e => { s.lost++; if (prevent) e.preventDefault(); });
    canvas.addEventListener('webglcontextrestored', () => s.restored++);
    return s;
};
r.all = [watch(document.getElementById('kept'), true), watch(document.getElementById('dropped'), false), watch(new OffscreenCanvas(4, 4), true)];
for (const s of r.all) s.ext.loseContext();
"#);
    let Scene { mut tab, .. } = checked_tab(MockTransport::default(), &html);
    tab.frame();
    assert_eq!(tab.eval("r.all.map(s => { s.gl.getError(); s.ext.restoreContext(); return [s.lost, s.gl.getError(), s.gl.isContextLost()].join(':'); }).join()"),
        "1:0:true,1:1282:true,1:0:true", "only a prevented loss may be restored (INVALID_OPERATION otherwise), and not within the turn");
    tab.frame();
    tab.frame();
    assert_eq!(tab.eval("r.all.map(s => [s.restored, s.gl.isContextLost()].join(':')).join()"), "1:false,0:true,1:false",
        "webglcontextrestored fires where the restore was allowed");
    tab.assert_clean("context restore");
}

/// The three.js `webgl_animation_keyframes` patterns in a frame, on the host GPU: a WebGL 2
/// canvas, a PNG Blob decoded by `createImageBitmap` with `flipY` (uploaded as stored whatever
/// UNPACK_FLIP_Y says) and mipmapped, PMREM-style scissored clears into RGBA16F tiles plus a
/// copy out of one tile, and a skinned-mesh loop: an RGBA32F bone texture rewritten between two
/// indexed VAO draws of one frame, a constant (disabled) color attribute, ten-plus rAF frames.
#[test]
fn keyframes_like_scene_in_frame() {
    // A 2x2 PNG: top row red, bottom row green.
    const PNG: &str = "137,80,78,71,13,10,26,10,0,0,0,13,73,72,68,82,0,0,0,2,0,0,0,2,8,6,0,0,0,114,182,13,36,0,0,0,17,73,68,65,84,120,156,99,248,207,192,240,31,132,65,8,12,1,69,204,7,249,202,39,25,207,0,0,0,0,73,69,78,68,174,66,96,130";
    let frame_html = format!(r#"<!doctype html><body style="margin:0"><canvas id=c width=64 height=64></canvas><script>
(async () => {{
{JS_MATH}
const r = {{ tags: [] }}; window.r = r;
try {{
  const gl = document.getElementById('c').getContext('webgl2', {{ antialias: true }});
  // Each GL error is named by the step before it: `step:code`.
  const ck = t => {{ const e = gl.getError(); if (e) r.tags.push(t + ':' + e); }};
  r.ext = !!gl.getExtension('EXT_color_buffer_float');
  const bmp = await createImageBitmap(new Blob([new Uint8Array([{PNG}])], {{ type: 'image/png' }}), {{ imageOrientation: 'flipY', premultiplyAlpha: 'none' }});
  gl.activeTexture(gl.TEXTURE0);
  const map = gl.createTexture(); gl.bindTexture(gl.TEXTURE_2D, map);
  gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, true);
  gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, bmp);
  gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, false);
  gl.generateMipmap(gl.TEXTURE_2D);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR_MIPMAP_LINEAR);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
  ck('upload');

  // PMREM: two tiles of one RGBA16F target cleared under scissors, one copied out.
  const f = new Float32Array(4), read = (x, y) => {{ gl.readPixels(x, y, 1, 1, gl.RGBA, gl.FLOAT, f); return Array.from(f); }};
  const atlas = gl.createTexture(); gl.bindTexture(gl.TEXTURE_2D, atlas); gl.texStorage2D(gl.TEXTURE_2D, 1, gl.RGBA16F, 32, 16);
  const fb = gl.createFramebuffer(); gl.bindFramebuffer(gl.FRAMEBUFFER, fb);
  gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, atlas, 0);
  r.fb = gl.checkFramebufferStatus(gl.FRAMEBUFFER);
  gl.enable(gl.SCISSOR_TEST);
  gl.viewport(0, 0, 16, 16); gl.scissor(0, 0, 16, 16); gl.clearColor(1, 0, 0, 1); gl.clear(gl.COLOR_BUFFER_BIT);
  gl.viewport(16, 0, 16, 16); gl.scissor(16, 0, 16, 16); gl.clearColor(0, 0, 2, 1); gl.clear(gl.COLOR_BUFFER_BIT);
  gl.disable(gl.SCISSOR_TEST);
  r.tiles = [read(4, 4), read(20, 12)];
  const copy = gl.createTexture(); gl.bindTexture(gl.TEXTURE_2D, copy); gl.texStorage2D(gl.TEXTURE_2D, 1, gl.RGBA16F, 16, 16);
  gl.copyTexSubImage2D(gl.TEXTURE_2D, 0, 0, 0, 16, 0, 16, 16);
  const fb2 = gl.createFramebuffer(); gl.bindFramebuffer(gl.FRAMEBUFFER, fb2);
  gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, copy, 0);
  r.copied = read(8, 8);
  ck('tiles');
  // 32-bit integer targets clear as texture data: a render pass into one aborts Apple's driver.
  const ifb = gl.createFramebuffer(); gl.bindFramebuffer(gl.FRAMEBUFFER, ifb);
  const r32 = gl.createTexture(); gl.bindTexture(gl.TEXTURE_2D, r32);
  gl.texImage2D(gl.TEXTURE_2D, 0, gl.R32UI, 4, 4, 0, gl.RED_INTEGER, gl.UNSIGNED_INT, null);
  gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, r32, 0);
  gl.clearBufferuiv(gl.COLOR, 0, new Uint32Array([4000000123, 7, 0, 0]));
  const u = new Uint32Array(4); gl.readPixels(1, 1, 1, 1, gl.RGBA_INTEGER, gl.UNSIGNED_INT, u);
  const rb = gl.createRenderbuffer(); gl.bindRenderbuffer(gl.RENDERBUFFER, rb);
  gl.renderbufferStorage(gl.RENDERBUFFER, gl.RGBA32I, 4, 4);
  gl.framebufferRenderbuffer(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.RENDERBUFFER, rb);
  gl.clearBufferiv(gl.COLOR, 0, new Int32Array([17, -42, 103, -2000000000]));
  const i = new Int32Array(4); gl.readPixels(2, 2, 1, 1, gl.RGBA_INTEGER, gl.INT, i);
  r.ints = [...u, ...i];
  ck('int32'); r.setup = r.tags; r.tags = [];
  gl.bindFramebuffer(gl.FRAMEBUFFER, null); gl.viewport(0, 0, 64, 64);

  // The skinned mesh: bone 0's x offset moves the quad; color is a constant attribute.
  const p = program(gl, `#version 300 es
in vec2 a_pos; in vec4 a_color; uniform sampler2D u_bones; out vec2 v_uv; out vec4 v_color;
void main() {{ vec4 b = texelFetch(u_bones, ivec2(0, 0), 0); v_uv = a_pos * 0.5 + 0.5; v_color = a_color;
  gl_Position = vec4(a_pos.x + b.x, a_pos.y, 0.0, 1.0); }}`, `#version 300 es
precision highp float; in vec2 v_uv; in vec4 v_color; uniform sampler2D u_map; out vec4 o;
void main() {{ o = texture(u_map, v_uv) * v_color; }}`);
  ck('link'); gl.useProgram(p); ck('use');
  gl.uniform1i(gl.getUniformLocation(p, 'u_map'), 0); gl.uniform1i(gl.getUniformLocation(p, 'u_bones'), 1); ck('unif');
  const vao = gl.createVertexArray(); gl.bindVertexArray(vao);
  attrib(gl, p, 'a_pos', buffer(gl, gl.ARRAY_BUFFER, new Float32Array([-1, -1, 1, -1, 1, 1, -1, 1])), 2);
  buffer(gl, gl.ELEMENT_ARRAY_BUFFER, new Uint16Array([0, 1, 2, 0, 2, 3])); ck('vao');
  const color = gl.getAttribLocation(p, 'a_color'); gl.disableVertexAttribArray(color); ck('color');
  gl.activeTexture(gl.TEXTURE1);
  const bones = gl.createTexture(); gl.bindTexture(gl.TEXTURE_2D, bones);
  gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA32F, 4, 4, 0, gl.RGBA, gl.FLOAT, new Float32Array(64)); ck('bones');
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.NEAREST); gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.NEAREST);
  gl.activeTexture(gl.TEXTURE0); gl.bindTexture(gl.TEXTURE_2D, map); ck('params');
  const bone = x => {{ gl.activeTexture(gl.TEXTURE1); gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, 1, 1, gl.RGBA, gl.FLOAT, new Float32Array([x, 0, 0, 0])); }};
  let n = 0;
  const frame = () => {{
    gl.clearColor(0, 0, 0, 1); gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT);
    // Two draws of one frame: the bone update between them must not reach the first.
    ck('clear'); bone(1); ck('bone'); gl.vertexAttrib4f(color, 1, 1, 1, 1); gl.drawElements(gl.TRIANGLES, 6, gl.UNSIGNED_SHORT, 0); ck('draw1');
    bone(-1); gl.vertexAttrib4f(color, 0.5, 0.5, 0.5, 1); gl.drawElements(gl.TRIANGLES, 6, gl.UNSIGNED_SHORT, 0); ck('draw2');
    if (++n < 12) {{ requestAnimationFrame(frame); return; }}
    r.px = [pixel(gl, 48, 8), pixel(gl, 16, 8), pixel(gl, 48, 56)]; ck('read');
    r.frames = n; r.done = true;
  }};
  requestAnimationFrame(frame);
}} catch (e) {{ r.fail = String(e) + ' ' + e.stack; r.done = true; }}
}})();
</script>"#);
    let mut mock = MockTransport::default();
    let mut res = RawHttpResponse::new(200, frame_html.into_bytes());
    res.headers.push(("Content-Type".into(), "text/html".into()));
    mock.insert("GET", &Url::parse(&format!("{ORIGIN}/kf.html")).unwrap(), res);
    let (backend, rasters) = hal();
    let cfg = config(WebGpuPolicy::AllowAll, Some(backend.clone() as Arc<dyn GpuBackend>), None);
    let mut tab = Tab::open(cfg, mock, &format!("{ORIGIN}/"), "<body style=margin:0><iframe src=/kf.html style='width:64px;height:64px;border:0'></iframe>");
    let r = "document.querySelector('iframe').contentWindow.r";
    let mut slowest = Duration::ZERO;
    for _ in 0..60 {
        if tab.eval(&format!("!!({r} && {r}.done)")) == "true" { break; }
        let start = std::time::Instant::now();
        tab.frame();
        slowest = slowest.max(start.elapsed());
    }
    tab.until(&format!("!!({r} && {r}.done)"), 10, "the keyframes-like scene finishes its frames");
    tab.assert_clean("keyframes-like scene");
    // Metal only for drawn work: Vulkan builds no web pipeline yet (see adversarial_security_suite),
    // so there a scissored tile clear, which is drawn, reports its error instead of clearing the whole target.
    let metal = rasters && backend.backend_name() == "hal-metal";
    let setup = format!("{r}.setup.filter(t => {metal} || !t.startsWith('tiles:'))");
    let got = tab.eval(&format!("JSON.stringify([{r}.fail || '', {r}.ext, {r}.fb, {r}.frames, {setup}])"));
    assert_eq!(got, "[\"\",true,36053,12,[]]", "no failure, float targets, a complete atlas, twelve frames, no GL error in uploads, tiles and 32-bit clears");
    eprintln!("keyframes-like scene: slowest frame {slowest:?}, GPU memory {} bytes", backend.stats_snapshot().total_vram_bytes);
    if !metal { return; }
    assert_eq!(tab.eval(&format!("JSON.stringify({r}.tiles)")), "[[1,0,0,1],[0,0,2,1]]", "scissored clears keep each tile");
    assert_eq!(tab.eval(&format!("JSON.stringify({r}.copied)")), "[0,0,2,1]", "copyTexSubImage2D copies the RGBA16F tile");
    assert_eq!(tab.eval(&format!("JSON.stringify({r}.ints)")), "[4000000123,0,0,1,17,-42,103,-2000000000]", "32-bit integer clears keep every bit");
    assert_eq!(tab.eval(&format!("{r}.tags.slice(0, 6).join()")), "", "the skinned draws raise no GL error");
    let px = tab.eval(&format!("JSON.stringify({r}.px)"));
    let px: Vec<Vec<i32>> = px.trim_matches(|c| c == '[' || c == ']').split("],[").map(|p| p.split(',').map(|v| v.parse().unwrap()).collect()).collect();
    let near = |p: &[i32], q: [i32; 4]| p.iter().zip(q).all(|(a, b)| (a - b).abs() <= 3);
    assert!(near(&px[0], [0, 255, 0, 255]), "the first draw keeps its bone (right half, bitmap row 0 green): {px:?}");
    assert!(near(&px[1], [0, 128, 0, 255]), "the second draw sees the new bone (left half, half color): {px:?}");
    assert!(near(&px[2], [255, 0, 0, 255]), "the bitmap uploads as stored, ignoring UNPACK_FLIP_Y (top red): {px:?}");
}

/// `blitFramebuffer` into the canvas (straight, mirrored and scaled, then from
/// COLOR_ATTACHMENT1), `ImageBitmap` uploads through a saved prototype method (a cross-origin
/// one throws before it writes; the canvas stays readable), and two `transferToImageBitmap`
/// calls of a WebGL OffscreenCanvas: the first holds the frame, the second a cleared one.
const BLITS: &str = r#"
(async () => {
const gl = document.getElementById('c').getContext('webgl2', { preserveDrawingBuffer: true, antialias: false });
const fb = gl.createFramebuffer(); gl.bindFramebuffer(gl.FRAMEBUFFER, fb);
const att = i => { const t = gl.createTexture(); gl.bindTexture(gl.TEXTURE_2D, t); gl.texStorage2D(gl.TEXTURE_2D, 1, gl.RGBA8, 4, 4);
  gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0 + i, gl.TEXTURE_2D, t, 0); return t; };
const t0 = att(0); att(1);
// Attachment 0: two red rows at the bottom, two green rows on top. Attachment 1: blue.
const rows = new Uint8Array(64); for (let i = 0; i < 16; i++) rows.set(i < 8 ? [255, 0, 0, 255] : [0, 255, 0, 255], i * 4);
gl.bindTexture(gl.TEXTURE_2D, t0);
gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, 4, 4, gl.RGBA, gl.UNSIGNED_BYTE, rows);
gl.drawBuffers([gl.NONE, gl.COLOR_ATTACHMENT1]); gl.clearBufferfv(gl.COLOR, 1, [0, 0, 1, 1]);
gl.bindFramebuffer(gl.DRAW_FRAMEBUFFER, null);
gl.blitFramebuffer(0, 0, 4, 4, 0, 0, 4, 4, gl.COLOR_BUFFER_BIT, gl.NEAREST);
gl.blitFramebuffer(0, 0, 4, 4, 4, 8, 8, 0, gl.COLOR_BUFFER_BIT, gl.NEAREST);
gl.readBuffer(gl.COLOR_ATTACHMENT1);
gl.blitFramebuffer(0, 0, 4, 4, 0, 4, 2, 8, gl.COLOR_BUFFER_BIT, gl.NEAREST);
r.blitErr = gl.getError();
gl.bindFramebuffer(gl.FRAMEBUFFER, null);
r.blit = [pixel(gl, 1, 0), pixel(gl, 1, 3), pixel(gl, 5, 0), pixel(gl, 5, 7), pixel(gl, 1, 6), pixel(gl, 3, 6)];
const upload = WebGL2RenderingContext.prototype.texImage2D;
const same = await createImageBitmap(await load('/tex.png')), other = await createImageBitmap(await load('https://cdn.other.test/tex.png'));
const tex = gl.createTexture(); gl.bindTexture(gl.TEXTURE_2D, tex);
upload.call(gl, gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, same); r.clean = gl.getError();
try { upload.call(gl, gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, other); r.tainted = 'uploaded'; } catch (e) { r.tainted = e.name; }
const tfb = gl.createFramebuffer(); gl.bindFramebuffer(gl.FRAMEBUFFER, tfb);
gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, tex, 0);
r.uploaded = pixel(gl, 0, 0); gl.bindFramebuffer(gl.FRAMEBUFFER, null);
r.readable = pixel(gl, 1, 0);
try { document.getElementById('c').toDataURL(); r.exported = 'exported'; } catch (e) { r.exported = e.name; }
const off = new OffscreenCanvas(2, 2), og = off.getContext('webgl2');
og.clearColor(0, 0, 1, 1); og.clear(og.COLOR_BUFFER_BIT);
const first = off.transferToImageBitmap(), second = off.transferToImageBitmap();
const c2 = document.createElement('canvas'); c2.width = c2.height = 2; const g2 = c2.getContext('2d');
const rgba = b => { g2.clearRect(0, 0, 2, 2); g2.drawImage(b, 0, 0); return Array.from(g2.getImageData(1, 1, 1, 1).data); };
r.transfers = [rgba(first), rgba(second)];
r.done = true;
})().catch(e => errs.push('threw: ' + e.message));
"#;

#[test]
fn blits_bitmap_uploads_and_offscreen_transfers() {
    let png = makepad_base64::base64_decode(RED_PNG.as_bytes()).expect("the test PNG");
    let mut transport = MockTransport::default();
    for url in [format!("{ORIGIN}/tex.png"), "https://cdn.other.test/tex.png".to_string()] {
        let mut response = RawHttpResponse::new(200, png.clone());
        response.headers.push(("content-type".into(), "image/png".into()));
        transport.insert("GET", &Url::parse(&url).unwrap(), response);
    }
    let (backend, rasters) = hal();
    let cfg = config(WebGpuPolicy::AllowAll, Some(backend.clone() as Arc<dyn GpuBackend>), None);
    let mut tab = Tab::open(cfg, transport, &format!("{ORIGIN}/"), &page("<canvas id=c width=8 height=8></canvas>", BLITS));
    tab.until("r.done === true || errs.length > 0", 12, "the blit page settles");
    assert_eq!(tab.eval("errs.join()"), "", "the page ran to its end");
    assert_eq!(tab.eval("[r.clean, r.tainted, r.exported].join()"), "0,SecurityError,exported",
        "a clean bitmap uploads, a cross-origin one throws and leaves the canvas exportable");
    // Metal only for pixels: Vulkan builds no web pipeline yet (see adversarial_security_suite).
    if !rasters || backend.backend_name() != "hal-metal" { return; }
    let (red, green, blue, clear) = ("[255,0,0,255]", "[0,255,0,255]", "[0,0,255,255]", "[0,0,0,0]");
    assert_eq!(tab.eval("r.blitErr"), "0", "the blits raise no GL error");
    assert_eq!(tab.eval("JSON.stringify(r.blit)"), format!("[{red},{green},{green},{red},{blue},{clear}]"),
        "straight, mirrored and scaled blits, then the blue COLOR_ATTACHMENT1 into the top-left corner");
    assert_eq!(tab.eval("JSON.stringify([r.uploaded, r.readable])"), format!("[{red},{red}]"), "the bitmap's pixels; readPixels still works");
    assert_eq!(tab.eval("JSON.stringify(r.transfers)"), format!("[{blue},{clear}]"), "the second transfer is a cleared frame");
}

/// Screen-space derivatives keep GL's orientation (window y up) on the canvas and in a
/// framebuffer: three.js `flatShading` takes its normal from `cross(dFdx(p), dFdy(p))`, so a
/// flipped `dFdy` turns every flat face away from its lights.
#[test]
fn derivatives_follow_gl_window_orientation_on_canvas_and_fbo() {
    let html = page("<canvas id=c width=8 height=8></canvas>", r#"
const gl = document.getElementById('c').getContext('webgl2', { antialias: false, preserveDrawingBuffer: true });
const p = program(gl, `#version 300 es
in vec2 aPos; out float vY; out float vX;
void main() { vY = aPos.y; vX = aPos.x; gl_Position = vec4(aPos, 0.0, 1.0); }`, `#version 300 es
precision highp float;
in float vY; in float vX; out vec4 o;
void main() {
  vec3 n = cross(vec3(dFdx(vX), 0.0, 0.0), vec3(0.0, dFdy(vY), 0.0));
  o = vec4(dFdy(gl_FragCoord.y) > 0.5 ? 1.0 : 0.0, dFdy(vY) > 0.0 ? 1.0 : 0.0, n.z > 0.0 ? 1.0 : 0.0, gl_FragCoord.y < 4.0 ? 1.0 : 0.6);
}`);
gl.useProgram(p);
attrib(gl, p, 'aPos', buffer(gl, gl.ARRAY_BUFFER, new Float32Array([-1,-1, 1,-1, 1,1, -1,-1, 1,1, -1,1])), 2);
gl.viewport(0, 0, 8, 8);
gl.drawArrays(gl.TRIANGLES, 0, 6);
r.canvas = [pixel(gl, 2, 1), pixel(gl, 2, 6)].join('|');
const tex = gl.createTexture();
gl.bindTexture(gl.TEXTURE_2D, tex);
gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA8, 8, 8, 0, gl.RGBA, gl.UNSIGNED_BYTE, null);
const fb = gl.createFramebuffer();
gl.bindFramebuffer(gl.FRAMEBUFFER, fb);
gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, tex, 0);
gl.drawArrays(gl.TRIANGLES, 0, 6);
r.fbo = [pixel(gl, 2, 1), pixel(gl, 2, 6)].join('|');
r.err = gl.getError();
"#);
    let (mut tab, _backend, rasters) = hal_tab(&html);
    tab.frame();
    tab.assert_clean("derivatives");
    assert_eq!(tab.eval("r.err"), "0");
    if !rasters { return; }
    // Bottom row (y 1) then top row (y 6): dFdy > 0 for rising y, the flat normal faces +z.
    let want = "255,255,255,255|255,255,255,153";
    assert_eq!(tab.eval("r.canvas"), want, "derivatives on the canvas");
    assert_eq!(tab.eval("r.fbo"), want, "derivatives in a framebuffer");
}

/// Back-face culling keeps GL's winding in a framebuffer as on the canvas: a render target's
/// y runs the other way on the GPU, and a counter-clockwise plane (three.js `FrontSide`) must
/// still be its front.
#[test]
fn culling_keeps_gl_winding_on_canvas_and_fbo() {
    let html = page("<canvas id=c width=8 height=8></canvas>", r#"
const gl = document.getElementById('c').getContext('webgl2', { antialias: false, preserveDrawingBuffer: true });
const p = program(gl, `#version 300 es
in vec2 aPos; void main() { gl_Position = vec4(aPos, 0.0, 1.0); }`, `#version 300 es
precision highp float; out vec4 o; void main() { o = gl_FrontFacing ? vec4(0.0, 1.0, 0.0, 1.0) : vec4(1.0, 0.0, 0.0, 1.0); }`);
gl.useProgram(p);
// Left half counter-clockwise, right half clockwise.
attrib(gl, p, 'aPos', buffer(gl, gl.ARRAY_BUFFER, new Float32Array([-1,-1, 0,-1, 0,1, -1,-1, 0,1, -1,1, 0,-1, 0,1, 1,1, 0,-1, 1,1, 1,-1])), 2);
gl.enable(gl.CULL_FACE);
function shot() {
  gl.viewport(0, 0, 8, 8); gl.clearColor(0, 0, 1, 1); gl.clear(gl.COLOR_BUFFER_BIT);
  gl.drawArrays(gl.TRIANGLES, 0, 12);
  return [pixel(gl, 1, 3), pixel(gl, 6, 3)].join('|');
}
r.canvas = shot();
const tex = gl.createTexture();
gl.bindTexture(gl.TEXTURE_2D, tex);
gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA8, 8, 8, 0, gl.RGBA, gl.UNSIGNED_BYTE, null);
gl.bindFramebuffer(gl.FRAMEBUFFER, gl.createFramebuffer());
gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, tex, 0);
r.fbo = shot();
r.err = gl.getError();
"#);
    let (mut tab, _backend, rasters) = hal_tab(&html);
    tab.frame();
    tab.assert_clean("culling");
    assert_eq!(tab.eval("r.err"), "0");
    if !rasters { return; }
    // The counter-clockwise half draws as front (green); the clockwise half is culled (clear blue).
    let want = "0,255,0,255|0,0,255,255";
    assert_eq!(tab.eval("r.canvas"), want, "culling on the canvas");
    assert_eq!(tab.eval("r.fbo"), want, "culling in a framebuffer");
}
