#![forbid(unsafe_code)]
//! 3D example pages as a gallery shows them: lazy thumbnails that leave the frames their
//! budget, module scripts and import maps inside a frame, a frame's canvases and geometry,
//! `createImageBitmap` from files and pictures (and the taint of cross-origin ones), Web Audio
//! buffers filled after assignment, sandboxed frames that run no script, and DevTools network
//! previews that stay bounded until the panel looks.

use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{AudioAutoplayPolicy, PageSession, ResourceOp, RuntimeConfig, RuntimeEvent, WebAudioPolicy};
use makepad_web_types::{FixedTextMeasurer, GpuBackend, MockGpuBackend, PageCommand, PageEvent, Size, WebGpuPolicy};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const ORIGIN: &str = "https://three.test/";
const WAIT: Duration = Duration::from_secs(4);

/// `(path or absolute URL, content type, body)`.
type Route = (String, &'static str, Vec<u8>);

fn route(path: &str, mime: &'static str, body: impl Into<Vec<u8>>) -> Route { (path.into(), mime, body.into()) }

/// `path` answers with a 302 to `to` (a route with no content type).
fn redirect(path: &str, to: &str) -> Route { (path.into(), "", to.into()) }

struct Site(Arc<MockTransport>);
impl NetTransport for Site {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.0.round_trip(req, limits)
    }
}

/// A `w`×`h` 24-bit BMP in one colour.
fn bmp(w: u32, h: u32, [r, g, b]: [u8; 3]) -> Vec<u8> {
    let row = (w * 3 + 3) & !3;
    let mut out = b"BM".to_vec();
    for v in [54 + row * h, 0, 54, 40, w, h] { out.extend(v.to_le_bytes()); }
    out.extend(1u16.to_le_bytes());
    out.extend(24u16.to_le_bytes());
    for v in [0, row * h, 2835, 2835, 0, 0] { out.extend(v.to_le_bytes()); }
    for _ in 0..h {
        for _ in 0..w { out.extend([b, g, r]); }
        out.resize(out.len() + (row - w * 3) as usize, 0);
    }
    out
}

struct Tab {
    page: PageSession,
    mock: Arc<MockTransport>,
    wake: mpsc::Receiver<()>,
    /// Every event the page sent that was not an eval result.
    events: Vec<RuntimeEvent>,
}

impl Tab {
    fn open(routes: &[Route], config: RuntimeConfig, html: &str) -> Self {
        let mut mock = MockTransport::default();
        for (path, mime, body) in routes {
            let mut res = if mime.is_empty() { RawHttpResponse::new(302, Vec::new()) } else { RawHttpResponse::new(200, body.clone()) };
            let header = if mime.is_empty() { ("Location", String::from_utf8_lossy(body).into_owned()) } else { ("Content-Type", (*mime).to_owned()) };
            res.headers.push((header.0.into(), header.1.into()));
            mock.insert("GET", &Url::parse_with_base(path, &Url::parse(ORIGIN).unwrap()).unwrap(), res);
        }
        let mock = Arc::new(mock);
        let (tx, wake) = mpsc::channel();
        let config = RuntimeConfig { wake: Some(Arc::new(move || { let _ = tx.send(()); })), ..config };
        let page = PageSession::with_transport(Size::new(800., 600.), config, Site(mock.clone()));
        let mut tab = Self { page, mock, wake, events: Vec::new() };
        tab.send(PageCommand::LoadHtml { base_url: ORIGIN.into(), html: html.into() });
        let events = tab.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
        tab.events.extend(events);
        tab
    }

    fn send(&mut self, cmd: PageCommand) -> Option<String> {
        let mut result = None;
        for e in self.page.handle_command(cmd, &mut FixedTextMeasurer) {
            match e {
                RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                    assert!(ok, "eval threw {value}");
                    result = Some(value);
                }
                other => self.events.push(other),
            }
        }
        result
    }

    fn eval(&mut self, script: &str) -> String {
        self.send(PageCommand::EvalJs { id: 1, source: script.into() }).expect("EvalResult")
    }

    /// Runs turns with animation frames until `condition` holds in the page's realm.
    fn wait_js(&mut self, condition: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let events = self.page.tick(true, &mut FixedTextMeasurer);
            self.events.extend(events);
            if self.eval(condition) == "true" { return; }
            if Instant::now() >= deadline {
                let got = self.eval("JSON.stringify(window.got || [])");
                let asked: Vec<String> = self.mock.requests().iter().map(|r| r.url.to_string()).collect();
                let console: Vec<&str> = self.events.iter().filter_map(|e| match e {
                    RuntimeEvent::Page(PageEvent::Console { message, .. }) => Some(message.as_str()), _ => None }).collect();
                panic!("timed out waiting for {condition}: got {got}, asked {asked:?}, console {console:?}");
            }
            let _ = self.wake.recv_timeout(Duration::from_millis(5));
        }
    }

    fn asked(&self, path: &str) -> bool { self.mock.requests().iter().any(|r| r.url.path() == path) }
}

#[test]
fn lazy_loading_images_defer_offscreen_and_do_not_starve_iframe_load() {
    let pic = bmp(2, 2, [0, 128, 255]);
    let mut routes: Vec<Route> = (0..40).map(|i| route(&format!("/thumb/{i}.bmp"), "image/bmp", pic.clone())).collect();
    routes.extend([route("/eager.bmp", "image/bmp", pic.clone()), route("/detached.bmp", "image/bmp", pic.clone()),
        route("/frame.html", "text/html", "<!doctype html><p>example")]);
    // A gallery of 40 lazy thumbnails, 300 px each, under an example frame; the budget holds a
    // dozen loads, so asking for every thumbnail up front would leave the frame out.
    let thumbs: String = (0..40).map(|i| format!("<img loading=lazy src=/thumb/{i}.bmp style='display:block;width:100px;height:300px'>")).collect();
    let html = format!("<!doctype html><body style='margin:0'>
        <iframe src=/frame.html style='display:block;width:200px;height:100px;border:0' onload='window.frameLoaded = true'></iframe>
        {thumbs}<img src=/eager.bmp style='display:block;width:10px;height:10px'>
        <script>const d = new Image(); d.loading = 'lazy'; d.src = '/detached.bmp';</script>");
    let config = RuntimeConfig { max_subresources: 12, ..RuntimeConfig::default() };
    let mut tab = Tab::open(&routes, config, &html);
    tab.wait_js("window.frameLoaded === true");
    let near: Vec<usize> = (0..40).filter(|i| tab.asked(&format!("/thumb/{i}.bmp"))).collect();
    // The view is 600 px tall; thumbnails up to 1.5 views below it load, the rest wait.
    assert_eq!(near, vec![0, 1, 2, 3, 4], "only the thumbnails near the view are asked for");
    assert!(tab.asked("/eager.bmp"), "an eager picture far below the view still loads");
    assert!(tab.asked("/detached.bmp"), "a lazy `new Image()` is not in a document and loads at once");
    let last = "document.querySelectorAll('img')[39]";
    assert_eq!(tab.eval(&format!("{last}.complete + ',' + {last}.naturalWidth")), "false,0");
    tab.eval("scrollTo(0, 11500); 0");
    tab.wait_js(&format!("{last}.naturalWidth === 2"));
    assert!(tab.asked("/thumb/39.bmp") && !tab.asked("/thumb/20.bmp"), "a scroll loads what came near the view, and only that");
}

#[test]
fn iframe_executes_importmap_and_module_scripts_and_exposes_3d_audio_globals() {
    let routes = [
        route("/lib/three.module.js", "text/javascript", "export const REVISION = '170'; export const realm = window.frameMarker;"),
        route("/lib/addons/orbit.js", "text/javascript", "import { REVISION } from 'three'; export class Orbit { name = 'orbit' + REVISION; }"),
        route("/lib/addons/late.js", "text/javascript", "export const late = 'late:' + window.frameMarker;"),
        route("/ex/after.js", "text/javascript", "order.push('defer');"),
        route("/ex/index.html", "text/html", r#"<!doctype html><title>example</title>
<script>window.frameMarker = 'frame'; window.order = [];</script>
<script type="importmap">{"imports": {"three": "../lib/three.module.js", "three/addons/": "../lib/addons/"}}</script>
<script type="module">
import * as THREE from 'three';
import { Orbit } from 'three/addons/orbit.js';
const w = window;
w.result = [THREE.REVISION, THREE.realm, new Orbit().name, window.frameMarker, document.title, import.meta.url,
  import.meta.resolve('three'), typeof WebGL2RenderingContext, typeof navigator.gpu, typeof AudioContext,
  typeof createImageBitmap, typeof VideoDecoder].join('|');
order.push('module');
setTimeout(() => { w.timerRealm = window.frameMarker; }, 0);
// A top-level await holds the deferred classic script and the frame's `load` behind it.
const { late } = await import('three/addons/late.js');
w.order.push(late);
</script>
<script defer src="after.js"></script>"#),
    ];
    let html = "<!doctype html><script>window.frameMarker = 'page';</script>
        <script type=module>import { realm } from '/lib/three.module.js'; window.pageRealm = realm;</script>
        <iframe src=/ex/index.html onload='window.atLoad = this.contentWindow.order.join()'></iframe>";
    let gpu = Arc::new(MockGpuBackend::new()) as Arc<dyn GpuBackend>;
    let config = RuntimeConfig { web_gpu_policy: WebGpuPolicy::AllowAll, gpu_backend: Some(gpu),
        web_audio_policy: WebAudioPolicy::AllowAll, ..RuntimeConfig::default() };
    let mut tab = Tab::open(&routes, config, html);
    tab.wait_js("window.atLoad !== undefined && window.pageRealm !== undefined");
    let page_globals = tab.eval("[typeof WebGL2RenderingContext, typeof navigator.gpu, typeof AudioContext, typeof createImageBitmap, typeof VideoDecoder].join('|')");
    assert_eq!(page_globals, "function|object|function|function|function");
    let frame = "document.querySelector('iframe').contentWindow";
    assert_eq!(tab.eval(&format!("{frame}.result")), format!(
        "170|frame|orbit170|frame|example|https://three.test/ex/index.html|https://three.test/lib/three.module.js|{page_globals}"),
        "the frame's import map, its own module instances, its realm and its 3D and audio globals");
    assert_eq!(tab.eval("window.pageRealm + ',' + window.frameMarker"), "page,page", "the page keeps its own module instance");
    assert_eq!(tab.eval("window.atLoad"), "module,late:frame,defer",
        "the module, its dynamic import from the frame's map, then the deferred script, all before the frame's load");
    tab.wait_js(&format!("{frame}.timerRealm !== undefined"));
    assert_eq!(tab.eval(&format!("{frame}.timerRealm")), "frame", "a module's callbacks run in its frame's realm");
}

#[test]
fn iframe_canvas_emits_frame_and_reports_iframe_bounding_rect() {
    let routes = [route("/gl.html", "text/html", r#"<!doctype html><body style="margin:0">
<canvas id=c width=64 height=32 style="display:block;margin:6px 0 0 10px"></canvas><canvas id=g width=48 height=24></canvas>
<script>
window.frameMarker = 'frame';
const x = document.getElementById('c').getContext('2d');
x.fillStyle = '#f00'; x.fillRect(0, 0, 64, 32);
const gl = document.getElementById('g').getContext('webgl2');
gl.clearColor(0, 1, 0, 1); gl.clear(gl.COLOR_BUFFER_BIT);
new ResizeObserver(e => { window.observed = e[0].contentRect.width + 'x' + e[0].contentRect.height + ':' + window.frameMarker; })
  .observe(document.getElementById('c'));
</script>"#)];
    let html = "<!doctype html><body style='margin:0'><div style='height:50px'></div>
        <iframe src=/gl.html style='display:block;margin-left:40px;width:300px;height:200px;border:0'></iframe>";
    let gpu = Arc::new(MockGpuBackend::new()) as Arc<dyn GpuBackend>;
    let config = RuntimeConfig { web_gpu_policy: WebGpuPolicy::AllowAll, gpu_backend: Some(gpu), ..RuntimeConfig::default() };
    let mut tab = Tab::open(&routes, config, html);
    let frame = "document.querySelector('iframe').contentWindow";
    tab.wait_js(&format!("{frame}.observed !== undefined"));
    assert_eq!(tab.eval(&format!("{frame}.observed")), "64x32:frame", "ResizeObserver measures the frame's box, in the frame's realm");
    let rect = tab.eval(&format!("(() => {{ const c = {frame}.document.getElementById('c'); const r = c.getBoundingClientRect();
        return [r.x, r.y, r.width, r.height, c.clientWidth, c.offsetLeft, c.getClientRects().length].join(); }})()"));
    assert_eq!(rect, "10,6,64,32,64,10,1", "geometry comes from the frame's own layout");
    let rgba = tab.events.iter().any(|e| matches!(e, RuntimeEvent::Resource(ResourceOp::PutCanvasRgba { width: 64, height: 32, .. })));
    assert!(rgba, "the frame's 2D canvas reaches the compositor");
    let gpu_frame = tab.events.iter().any(|e| matches!(e, RuntimeEvent::Resource(ResourceOp::PutCanvasGpu { surface, .. })
        if surface.width == 48 && surface.height == 24));
    assert!(gpu_frame, "the frame's WebGL2 canvas reaches the compositor");
}

#[test]
fn create_image_bitmap_decodes_blob_and_html_image_element() {
    let pic = bmp(2, 2, [10, 200, 30]);
    let routes = [route("/pic.bmp", "image/bmp", pic.clone()), route("/bad.png", "image/png", "not a picture"),
        route("https://cdn.other.test/pic.bmp", "image/bmp", pic), redirect("/hop.bmp", "https://cdn.other.test/pic.bmp")];
    let html = "<!doctype html><canvas id=same width=4 height=4></canvas><canvas id=other width=4 height=4></canvas>
<canvas id=hop width=4 height=4></canvas><script>
window.got = [];
const fail = tag => e => got.push(tag + ':' + e.name);
// What a 2D canvas that drew `b` reads back: a cross-origin picture taints it.
const pixel = b => {
  const c = document.createElement('canvas'); c.width = 2; c.height = 2;
  const x = c.getContext('2d'); x.drawImage(b, 0, 0);
  let px; try { px = [...x.getImageData(1, 1, 1, 1).data].join(','); } catch (e) { px = 'read-' + e.name; }
  return b.width + 'x' + b.height + ':' + px;
};
// WebGL refuses a picture that is not origin-clean at the upload itself.
const upload = (b, id) => {
  const gl = document.getElementById(id).getContext('webgl2');
  gl.bindTexture(gl.TEXTURE_2D, gl.createTexture());
  try { gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, b); } catch (e) { return 'upload-' + e.name; }
  try { gl.readPixels(0, 0, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(4)); } catch (e) { return 'readback-' + e.name; }
  return 'clean';
};
const frame = b => { try { new VideoFrame(b, { timestamp: 0 }).close(); return 'frame'; } catch (e) { return 'frame-' + e.name; } };
const picture = (tag, src, id) => {
  const i = new Image(); i.src = src;
  i.onload = () => createImageBitmap(i).then(b => got.push([tag, pixel(b), upload(b, id), frame(b)].join(':')), fail(tag));
};
fetch('/pic.bmp').then(r => r.blob()).then(b => createImageBitmap(b)).then(b => got.push('blob:' + pixel(b)), fail('blob'));
fetch('/bad.png').then(r => r.blob()).then(b => createImageBitmap(b)).catch(fail('bad'));
picture('img', '/pic.bmp', 'same');
picture('cross-origin', 'https://cdn.other.test/pic.bmp', 'other');
// A same-origin URL whose answer came from another origin: the redirect chain decides.
picture('redirected', '/hop.bmp', 'hop');
createImageBitmap(new Image()).catch(fail('undecoded'));
</script>";
    let gpu = Arc::new(MockGpuBackend::new()) as Arc<dyn GpuBackend>;
    let config = RuntimeConfig { web_gpu_policy: WebGpuPolicy::AllowAll, gpu_backend: Some(gpu), ..RuntimeConfig::default() };
    let mut tab = Tab::open(&routes, config, html);
    tab.wait_js("got.length === 6");
    let got = tab.eval("got.slice().sort().join(' ')");
    let got: Vec<&str> = got.split(' ').collect();
    assert_eq!(got[..2], ["bad:InvalidStateError", "blob:2x2:10,200,30,255"], "a file decodes to its pixels, a broken one rejects");
    assert_eq!(got[2], "cross-origin:2x2:read-SecurityError:upload-SecurityError:frame-SecurityError",
        "a cross-origin picture's bitmap taints the canvas it is drawn on, and WebGL and VideoFrame refuse it");
    assert_eq!(got[3], "img:2x2:10,200,30,255:clean:frame", "a same-origin picture's bitmap is read, uploaded and framed");
    assert_eq!(got[4], "redirected:2x2:read-SecurityError:upload-SecurityError:frame-SecurityError",
        "a same-origin URL redirected to another origin is as tainted as a cross-origin one");
    assert_eq!(got[5], "undecoded:InvalidStateError", "a picture with no pixels yet rejects");
}

#[test]
fn audio_buffer_source_reads_channel_data_filled_after_buffer_assignment() {
    let html = "<!doctype html><script>
const ctx = new OfflineAudioContext(1, 256, 48000);
const buf = ctx.createBuffer(1, 256, 48000);
const src = ctx.createBufferSource();
src.buffer = buf;
buf.getChannelData(0).fill(0.25);
const name = f => { try { f(); return 'ok'; } catch (e) { return e.name; } };
// One non-null buffer per source, `null` before or between notwithstanding.
const once = ctx.createBufferSource();
window.again = [name(() => src.buffer = ctx.createBuffer(1, 8, 48000)), name(() => { once.buffer = null; once.buffer = buf; }),
  name(() => once.buffer = null), name(() => once.buffer = ctx.createBuffer(1, 8, 48000))].join();
// An offset at or past the end copies nothing, while the channel is in Rust and once script holds it.
const small = ctx.createBuffer(1, 4, 48000), two = new Float32Array([0.5, 0.75]);
small.copyToChannel(two, 0, 4); small.copyToChannel(two, 0, 1e6); small.copyToChannel(two, 0, 3);
const before = [...small.getChannelData(0)].join();
small.copyToChannel(two, 0, 9); small.copyToChannel(two, 0, 2);
window.copied = before + '|' + [...small.getChannelData(0)].join();
src.connect(ctx.destination);
src.start();
ctx.startRendering().then(r => { const d = r.getChannelData(0); window.got = [src.buffer === buf, d[0], d[128], d[255]].join(); });
// A realtime source due further out than a Duration holds sleeps instead of panicking the tab.
const live = new AudioContext();
const far = live.createBufferSource(); far.buffer = live.createBuffer(1, 128, 48000); far.connect(live.destination); far.start(1e300);
const held = live.createConstantSource(); held.connect(live.destination); held.start(); held.stop(1e300);
window.liveCtx = live;
window.liveAtStart = live.state;
</script>";
    let config = RuntimeConfig { web_audio_policy: WebAudioPolicy::AllowAll, audio_autoplay: AudioAutoplayPolicy::Allow, ..RuntimeConfig::default() };
    let mut tab = Tab::open(&[], config, html);
    tab.wait_js("window.got !== undefined");
    assert_eq!(tab.eval("window.got"), "true,0.25,0.25,0.25", "the samples written after `.buffer =` are the ones played");
    assert_eq!(tab.eval("window.again"), "InvalidStateError,ok,ok,InvalidStateError", "a source takes one buffer, null or not in between");
    assert_eq!(tab.eval("window.copied"), "0,0,0,0.5|0,0,0.5,0.75", "copyToChannel past the end copies nothing");
    // W3C: suspended at construction; with autoplay allowed, running from a later task.
    assert_eq!(tab.eval("window.liveAtStart"), "suspended", "a new realtime context starts suspended");
    tab.wait_js("liveCtx.state === 'running'");
    let wake = tab.page.next_wakeup();
    assert!(wake.is_none_or(|d| d >= Duration::from_secs(60)), "a far-off end is no near wake-up: {wake:?}");
}

#[test]
fn sandboxed_iframes_run_no_script_and_console_assert_reports_failures() {
    let blocked = r#"<!doctype html><script type="importmap">{"imports": {"m": "/sb/m.js"}}</script>
<script type="module">import 'm'; top.ran.push('blocked-module');</script>
<script>top.ran.push('blocked-classic');</script><script src="/sb/c.js"></script>
<noscript><p id="ns">scripts are off</p></noscript>"#;
    let routes = [
        route("/sb/blocked.html", "text/html", blocked),
        route("/sb/outer.html", "text/html", r#"<!doctype html><script>top.ran.push('outer');</script><iframe id="inner" src="/sb/blocked.html"></iframe>"#),
        route("/sb/open.html", "text/html", r#"<!doctype html><script type="importmap">{"imports": {"m": "/sb/m.js"}}</script>
<script type="module">import 'm'; top.ran.push('open-module');</script>"#),
        route("/sb/m.js", "text/javascript", "top.ran.push('m');"),
        route("/sb/c.js", "text/javascript", "top.ran.push('blocked-external');"),
    ];
    // `b` holds a frame with no `sandbox` of its own: it inherits its parent's.
    let html = r#"<!doctype html><script>window.ran = []; window.loads = 0;
console.assert(true, 'quiet'); console.assert(0); console.assert('', 'sum', 2);</script>
<iframe id="a" sandbox="allow-same-origin" src="/sb/blocked.html" onload="loads++"></iframe>
<iframe id="b" sandbox="allow-same-origin" src="/sb/outer.html" onload="loads++"></iframe>
<iframe id="c" sandbox="allow-same-origin ALLOW-SCRIPTS" src="/sb/open.html" onload="loads++"></iframe>"#;
    let mut tab = Tab::open(&routes, RuntimeConfig::default(), html);
    let inner = "document.getElementById('b').contentDocument?.getElementById('inner')";
    tab.wait_js(&format!("loads === 3 && ran.includes('open-module') && !!{inner}?.contentDocument?.body"));
    tab.eval("for (const id of ['a', 'c']) { const d = document.getElementById(id).contentDocument, s = d.createElement('script');
        s.textContent = `top.ran.push('${id}-dynamic')`; d.body.appendChild(s); } 0");
    assert_eq!(tab.eval("ran.slice().sort().join()"), "c-dynamic,m,open-module",
        "only the frame with allow-scripts runs its import map, modules and inserted scripts");
    let noscript = |frame: &str| format!("{frame}.contentDocument.getElementById('ns') !== null");
    assert_eq!(tab.eval(&format!("[{}, {}].join()", noscript("document.getElementById('a')"), noscript(inner))), "true,true",
        "a sandboxed frame and the frame nested in it parse with scripting off");
    assert!(!tab.asked("/sb/c.js"), "a sandboxed frame fetches no script");
    let asserts: Vec<(u8, &str)> = tab.events.iter().filter_map(|e| match e {
        RuntimeEvent::Page(PageEvent::Console { level, message }) if message.contains("Assertion") || message.contains("quiet") => Some((*level, message.as_str())),
        _ => None }).collect();
    assert_eq!(asserts, [(3, "Assertion failed"), (3, "Assertion failed: sum 2")], "console.assert logs only a failed assertion, as an error");
}

#[test]
fn devtools_net_bounds_preview_bytes_until_inspected() {
    const CAP: usize = 512 * 1024;
    let big = "b".repeat(64 * 1024);
    let mut routes: Vec<Route> = (0..10).map(|i| route(&format!("/big{i}.txt"), "text/plain", big.clone())).collect();
    routes.push(route("/late.txt", "text/plain", big.clone()));
    let mut tab = Tab::open(&routes, RuntimeConfig::default(), "<!doctype html><p>log");
    tab.eval("window.got = 0; for (let i = 0; i < 10; i++) fetch('/big' + i + '.txt').then(r => r.text()).then(() => got++); 0");
    tab.wait_js("got === 10");
    // Nobody has looked yet: ten 64 KiB previews would be 640 KiB.
    let entries = tab.page.devtools_network_entries();
    let bigs: Vec<_> = entries.iter().filter(|e| e.url.contains("/big")).collect();
    let kept: usize = entries.iter().filter_map(|e| e.response_preview.as_ref()).map(String::len).sum();
    assert_eq!(bigs.len(), 10);
    assert!(kept <= CAP, "{kept} preview bytes kept before the log was inspected");
    let dropped = bigs.iter().filter(|e| e.response_preview.is_none() && e.preview_truncated).count();
    assert!((2..=3).contains(&dropped), "{dropped} previews dropped past the bound");
    // The panel looked: from now on every answer keeps its preview.
    tab.eval("fetch('/late.txt').then(r => r.text()).then(() => got++); 0");
    tab.wait_js("got === 11");
    let entries = tab.page.devtools_network_entries();
    let late = entries.iter().find(|e| e.url.ends_with("/late.txt")).expect("the late fetch's entry");
    assert_eq!(late.response_preview.as_ref().map(String::len), Some(64 * 1024));
}

#[test]
fn a_frames_live_audio_context_closes() {
    let routes = [route("/audio.html", "text/html", "<!doctype html><script>
const ctx = new AudioContext();
ctx.close().then(() => top.got.push(ctx.state), e => top.got.push(e.name));
ctx.close().then(() => top.got.push('twice'), e => top.got.push(e.name));
</script>")];
    let html = "<!doctype html><script>window.got = []</script><iframe src=/audio.html></iframe>";
    let config = RuntimeConfig { web_audio_policy: WebAudioPolicy::AllowAll, ..RuntimeConfig::default() };
    let mut tab = Tab::open(&routes, config, html);
    tab.wait_js("got.length === 2");
    assert_eq!(tab.eval("got.slice().sort().join()"), "InvalidStateError,closed");
}
