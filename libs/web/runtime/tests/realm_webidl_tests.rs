//! Each window has its own platform objects and prototypes, `WindowProxy` and the
//! `[LegacyUnforgeable]` properties behave as HTML says, and interface objects and
//! operations carry their WebIDL descriptors.

#![forbid(unsafe_code)]

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
#[cfg(feature = "webgl")]
use makepad_web_types::{GpuBackend, MockGpuBackend, WebGpuPolicy};
#[cfg(feature = "webgl")]
use std::sync::Arc;

/// Evaluates `script` in a secure page that has one `about:blank` frame, `f`, whose window is
/// `w`, and answers the printed result.
fn eval_with(config: RuntimeConfig, script: &str) -> String {
    let mut page = PageSession::with_transport(Size::new(480., 320.), config, MockTransport::default());
    let load = PageCommand::LoadHtml { base_url: "https://example.com/".into(), html: "<body><iframe></iframe>".into() };
    page.handle_command(load, &mut FixedTextMeasurer);
    let source = format!("var f = document.querySelector('iframe'), w = f.contentWindow; {script}");
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { value, .. }) => Some(value),
        _ => None,
    }).expect("evaluation result")
}

fn all_true(checks: &[&str]) {
    all_true_with(RuntimeConfig::default(), checks);
}

fn all_true_with(config: RuntimeConfig, checks: &[&str]) {
    let script = format!("[{}].map((ok, i) => ok === true ? '' : i + ':' + ok).filter(String).join()", checks.join(","));
    assert_eq!(eval_with(config, &script), "", "{checks:?}");
}

#[test]
fn crypto_subtle_is_per_window() {
    all_true(&[
        "w.crypto.subtle instanceof w.SubtleCrypto",
        "w.crypto.subtle !== crypto.subtle",
        "w.crypto.subtle === w.crypto.subtle",
        "crypto.subtle instanceof SubtleCrypto",
        "Object.getOwnPropertyDescriptor(Crypto.prototype, 'subtle').get.call(w.crypto) === w.crypto.subtle",
        "w.eval('crypto.subtle instanceof SubtleCrypto')",
    ]);
}

#[test]
fn lazy_interfaces_belong_to_their_window() {
    // Getters taken while still lazy, and the frame's element first: its prelude runs
    // before the page's ever does. The descriptor holds the frame's own class (`w.name`
    // answers a script class behind its realm-switching wrapper).
    for name in ["DOMPoint", "CSSUnitValue"] {
        all_true(&[&format!("(() => {{ const get = Object.getOwnPropertyDescriptor(window, '{name}').get, theirs = get.call(w); \
            return theirs === Object.getOwnPropertyDescriptor(w, '{name}').value && get.call(window) !== theirs }})()")]);
    }
    all_true(&[
        "String(w.document.body.computedStyleMap().get('display')) === 'block'",
        "w.DOMMatrix !== DOMMatrix",
        "w.CSSStyleValue !== CSSStyleValue",
        "new w.DOMMatrix() instanceof w.DOMMatrix",
        "w.CSS.px(1) instanceof w.CSSStyleValue",
        "String(f.computedStyleMap().get('display')) === 'inline'",
    ]);
    all_true(&[
        "(() => { const m = Element.prototype.computedStyleMap; const a = m.call(document.body); \
          Element.prototype.computedStyleMap = function() { return m.call(this) }; \
          return document.body.computedStyleMap().constructor === a.constructor })()",
    ]);
}

#[test]
fn window_proxy_identity_prototype_and_unforgeables() {
    all_true(&[
        "Object.getPrototypeOf(w) === w.Window.prototype",
        "w.eval('Object.getPrototypeOf(window) === Window.prototype')",
        "w === w.window && w === w.self && w === w.frames",
        "w.parent === window && w.top === window && w.parent.window === window",
        "Object.getOwnPropertyDescriptor(w, 'window').get.call(w) === w",
        "w.eval('parent === top && top.window === top && window === self')",
        "Object.setPrototypeOf(w, Object.getPrototypeOf(w)) === w",
        "Reflect.setPrototypeOf(w, {}) === false",
        "['window', 'document', 'location', 'top'].every(k => !Object.getOwnPropertyDescriptor(window, k).configurable)",
        "['window', 'document', 'location', 'top'].every(k => w.eval(`Object.getOwnPropertyDescriptor(window, '${k}').configurable`) === false)",
        "['window', 'document', 'location', 'top'].every(k => Reflect.deleteProperty(w, k) === false)",
    ]);
    // Named frames still resolve, now through the window properties object alone.
    all_true(&[
        "(() => { w.document.body.innerHTML = '<iframe name=kid></iframe><div id=box></div>'; \
          return 'kid' in w && w.kid !== undefined && w.kid === w[0] && w.box.id === 'box' && w.eval('kid === frames[0]') })()",
    ]);
}

#[test]
fn navigator_screen_and_performance_are_per_window() {
    all_true(&[
        "w.navigator.languages instanceof w.Array",
        "Object.isFrozen(w.navigator.languages) && w.navigator.languages.join() === navigator.languages.join()",
        "w.navigator.plugins !== navigator.plugins && w.navigator.plugins instanceof w.PluginArray",
        "w.navigator.mimeTypes !== navigator.mimeTypes && w.navigator.plugins[0][0] === w.navigator.mimeTypes[0]",
        "w.navigator.mimeTypes[0].enabledPlugin === w.navigator.plugins[0]",
        "['webdriver', 'plugins', 'mimeTypes'].every(key => { \
          const get = Object.getOwnPropertyDescriptor(Navigator.prototype, key).get; \
          return get.call(w.navigator) === w.navigator[key] && [Navigator.prototype, Object.create(navigator), new Proxy(navigator, {})].every(fake => { \
            try { get.call(fake); return false } catch (e) { return e instanceof TypeError } }) })",
        "w.screen.orientation !== screen.orientation && w.screen.orientation instanceof w.ScreenOrientation",
        "w.screen.orientation === w.screen.orientation",
        "w.performance !== performance",
        "w.performance.navigation instanceof w.PerformanceNavigation && w.performance.navigation !== performance.navigation",
        "(() => { w.eval(`performance.mark('m')`); return w.performance.getEntriesByName('m')[0] instanceof w.PerformanceMark })()",
    ]);
}

#[test]
fn client_information_alias_follows_its_window_until_replaced() {
    all_true(&[
        "window.clientInformation === navigator && w.clientInformation === w.navigator && w.navigator !== navigator",
        "(() => { const { get, set } = Object.getOwnPropertyDescriptor(window, 'clientInformation'); \
          const child = w.navigator; if (get.call(w) !== child) return false; \
          set.call(w, 42); return w.clientInformation === 42 && w.navigator === child && get.call(w) === child \
            && window.clientInformation === navigator && Object.getOwnPropertyDescriptor(w, 'clientInformation').writable })()",
        "(() => { try { return Object.create(window).clientInformation } catch (e) { return e instanceof TypeError } })()",
    ]);
}

#[test]
fn webidl_descriptors_and_constructor_lengths() {
    all_true(&[
        "['appendChild', 'getAttribute'].every(k => Object.getOwnPropertyDescriptor(k in Node.prototype ? Node.prototype : Element.prototype, k).enumerable)",
        // `Window` is `[Global]`: its operations are the window's own.
        "Object.getOwnPropertyDescriptor(window, 'postMessage').enumerable && !('postMessage' in Window.prototype)",
        "!Object.getOwnPropertyDescriptor(Node.prototype, 'constructor').enumerable",
        "[Node, Element, HTMLElement, EventTarget, Document, Window, AbortController, DOMException, Headers, Response, ReadableStream, MediaSource, Blob].every(c => c.length === 0)",
        "[Event, CustomEvent, MouseEvent, Request, URL].every(c => c.length === 1)",
        "File.length === 2",
        "w.Event.length === 1 && w.Node.length === 0",
    ]);
}

#[test]
fn error_stacks_cross_windows() {
    // The default profile's traces are frames only, so the frame is what identifies them.
    all_true(&[
        "Error.prototype.__lookupGetter__('stack').call(w.eval(`(function farAway() { return new Error() })()`)).includes('farAway')",
        "(function nearBy() { return w.Error.prototype.__lookupGetter__('stack').call(new Error()).includes('nearBy') })()",
        "w.eval(`(function captured() { var o = {}; Error.captureStackTrace(o); return o.stack })()`).includes('captured')",
        "w.Error.stackTraceLimit === 16",
    ]);
}

#[cfg(feature = "webgl")]
#[test]
fn webgl_objects_belong_to_their_window() {
    let config = RuntimeConfig {
        web_gpu_policy: WebGpuPolicy::AllowAll,
        gpu_backend: Some(Arc::new(MockGpuBackend::new()) as Arc<dyn GpuBackend>),
        ..RuntimeConfig::default()
    };
    all_true_with(config, &[
        "(() => { const gl = w.document.createElement('canvas').getContext('webgl2'); w.gl = gl; \
          return gl instanceof w.WebGL2RenderingContext && !(gl instanceof WebGL2RenderingContext) })()",
        "w.gl.createBuffer() instanceof w.WebGLBuffer",
        "w.gl.createTexture() instanceof w.WebGLTexture",
        "document.createElement('canvas').getContext('webgl') instanceof WebGLRenderingContext",
        "new WebGLContextEvent('webglcontextlost') instanceof Event && Object.getPrototypeOf(WebGLContextEvent) === Event",
        "new w.WebGLContextEvent('x') instanceof w.Event",
        "Object.getOwnPropertyDescriptor(WebGLRenderingContext.prototype, 'canvas').get.name === 'get canvas'",
    ]);
}
