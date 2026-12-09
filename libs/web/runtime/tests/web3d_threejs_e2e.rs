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

    /// Runs up to `max` frames until `cond` (a JS expression) is true, then keeps taking the
    /// workers' answers (fetches, decodes) for a while; panics with `what` if it never is.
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
        c.addEventListener('webglcontextlost', e => { window.lostEvents++; window.lostMessage = e.statusMessage; e.preventDefault(); });
        const b = gl.createBuffer(); gl.bindBuffer(gl.ARRAY_BUFFER, b); gl.bufferData(gl.ARRAY_BUFFER, 65536, gl.STATIC_DRAW);
        window.ctx = d.getContext('webgpu');
        navigator.gpu.requestAdapter().then(a => a.requestDevice()).then(dev => {
            window.device = dev; dev.lost.then(i => { window.deviceLost = i.reason + ':' + i.message; });
            dev.createBuffer({ size: 4096, usage: GPUBufferUsage.STORAGE });
            ctx.configure({ device: dev, format: navigator.gpu.getPreferredCanvasFormat() });
        });
        return [gl instanceof WebGL2RenderingContext, c.getContext('webgl2') === gl, c.getContext('webgl') === null,
            c.getContext('2d') === null, ctx instanceof GPUCanvasContext].join(); })()");
    assert_eq!(live, "true,true,true,true,true", "an allowed origin gets live contexts");
    tab.until("window.device !== undefined", 6, "requestDevice resolves");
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
        self.emitted.lock().unwrap().push(blob_text(compiled.blob));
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
    p.color_targets.iter().any(|t| t.blend.is_some_and(|b| (b.color.src_factor, b.color.dst_factor) == (GpuBlendFactor::SrcAlpha, GpuBlendFactor::One)))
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
        r.done = true; })(); 1");
    tab.until("r.done === true", 10, "toDataURL and drawImage settle");
    tab.assert_clean("compositing");
    assert_eq!(tab.eval("[r.err, r.prefix, r.jpeg, r.zero, r.twoD].join('|')"),
        "0|data:image/png;base64,|data:image/png;base64,|data:,|data:image/png;base64,", "toDataURL is always a PNG");

    // The frame crosses to the renderer as a GPU picture: shared in place on a GPU that shares.
    let frames = tab.gpu_frames();
    let (handle, backing, w, h) = frames.last().cloned().expect("a PutCanvasGpu for the WebGL canvas");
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
  // The refused upload still taints the canvas (the conservative choice): nothing reads it back.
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
        "none,0,SecurityError,copied,SecurityError,SecurityError", "cross-origin pictures are refused and never read back");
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
