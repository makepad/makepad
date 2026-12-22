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
    eval(&mut page, script)
}

fn eval(page: &mut PageSession, script: &str) -> String {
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
        "(() => { const {get, set} = Object.getOwnPropertyDescriptor(w, 'performance'); \
          const p = w.performance; if (get.call(null) !== p || get.call(window) !== performance) return false; \
          set.call(w, 42); const replaced = w.performance === 42 && get.call(w) === p; \
          w.performance = p; return replaced })()",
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
        "w.Error.stackTraceLimit === 10",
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

#[test]
fn detached_window_members_select_their_own_global() {
    assert_eq!(eval_with(RuntimeConfig::default(), r#"
        const failures = [];
        for (const win of [window, w]) {
            const {setTimeout: timer, requestAnimationFrame: raf, addEventListener: listen,
                dispatchEvent: send, removeEventListener: remove, postMessage: post,
                getComputedStyle: style, matchMedia: media, queueMicrotask: queue,
                structuredClone: copy, atob: decode, reportError: report, fetch: request} = win;
            const get = Object.getOwnPropertyDescriptor(win, 'document').get;
            if (get() !== win.document || get.call(null) !== win.document || get.apply(w, []) !== w.document)
                failures.push('document');
            let seen = 0, errors = 0;
            const receive = () => seen++;
            listen('test', receive);
            win.dispatchEvent(new Event('test'));
            send.call(null, new Event('test'));
            remove.apply(null, ['test', receive]);
            win.dispatchEvent(new Event('test'));
            if (seen !== 2) failures.push('listener ' + seen);
            win.addEventListener('error', e => { e.preventDefault(); errors++; }, {once:true});
            report.call(null, 42);
            if (errors !== 1) failures.push('error');
            win.clearTimeout(timer(() => {}, 10));
            win.cancelAnimationFrame(raf.call(null, () => {}));
            queue(() => {});
            post.apply(null, ['test', '*']);
            request('data:text/plain,ok').catch(() => {});
            if (!style(win.document.body) || !media('all').matches || decode('YQ==') !== 'a'
                || copy({x:1}).x !== 1) failures.push('operation');
        }
        failures.join()
    "#), "");
}

#[test]
fn window_operations_check_the_brand_before_coercion() {
    assert_eq!(eval_with(RuntimeConfig::default(), r#"
        const bad = [], noop = () => {};
        const trap = {toString() { throw new RangeError() }};
        for (const [fn, ...args] of [[setTimeout, noop], [setInterval, noop],
            [requestAnimationFrame, noop], [cancelAnimationFrame, trap], [addEventListener, trap, noop],
            [getComputedStyle, document.body, trap], [matchMedia, trap], [atob, trap],
            [structuredClone, 1], [queueMicrotask, noop], [reportError, 1],
            [postMessage, 'x', '*'], [open, trap], [close], [getSelection],
            [Object.getOwnPropertyDescriptor(window, 'opener').get]]) {
            try { fn.apply(Object.create(window), args); bad.push(fn.name) }
            catch (e) { if (!(e instanceof TypeError)) bad.push(fn.name + ':' + e.name) }
        }
        for (const fn of [atob, btoa, setTimeout, setInterval, cancelAnimationFrame]) {
            try { fn(); bad.push(fn.name + ' arity') }
            catch (e) { if (!(e instanceof TypeError)) bad.push(fn.name + ':' + e.name) }
        }
        bad.join()
    "#), "");
}

#[test]
fn borrowed_platform_members_require_a_real_implementer() {
    assert_eq!(eval_with(RuntimeConfig::default(), r#"
        const bad = [], getter = (p, key) => Object.getOwnPropertyDescriptor(p, key).get;
        for (const [fn, fake, ...args] of [
            [crypto.getRandomValues, Object.create(crypto), new Uint8Array(0)],
            [navigator.javaEnabled, {}], [getter(Screen.prototype, 'width'), Object.create(Screen.prototype)],
            [getter(Screen.prototype, 'orientation'), {}], [getter(Document.prototype, 'body'), document.body],
            [getter(Document.prototype, 'compatMode'), document.body], [document.hasFocus, {}],
            [document.getSelection, window], [getSelection, document],
            [getter(HTMLIFrameElement.prototype, 'contentWindow'), document.body],
            [getter(HTMLIFrameElement.prototype, 'contentDocument'), document.body],
            [getter(HTMLIFrameElement.prototype, 'contentDocument'), document.createElement('object')],
            [getter(HTMLObjectElement.prototype, 'contentWindow'), f],
            [getter(Document.prototype, 'pictureInPictureEnabled'), document.body],
            [getter(Document.prototype, 'pictureInPictureElement'), document.body],
            [Element.prototype.setAttribute, document, 'k', 'v'], [Element.prototype.hasAttribute, document, 'k'],
            [Element.prototype.removeAttribute, document, 'k'],
            [Node.prototype.hasChildNodes, {}], [Element.prototype.getAttribute, document, 'id'],
            [URL.prototype.toString, {}], [Headers.prototype.get, {}, 'x'], [Request.prototype.clone, {}],
            [Response.prototype.clone, {}], [AbortController.prototype.abort, {}],
            [Storage.prototype.getItem, {}, 'x'], [MessagePort.prototype.start, {}],
            [Performance.prototype.now, {}]]) {
            try { fn.call(fake, ...args); bad.push(fn.name) }
            catch (e) { if (!(e instanceof TypeError)) bad.push(fn.name + ':' + e.name) }
        }
        if (getter(Screen.prototype, 'orientation').call(w.screen) !== w.screen.orientation) bad.push('orientation');
        const view = new w.Uint8Array(0);
        if (crypto.getRandomValues.call(w.crypto, view) !== view) bad.push('crypto');
        if (document.hasFocus.call(new Document())) bad.push('inactive');
        bad.join()
    "#), "");
}

#[test]
fn dom_mixins_require_the_interface_that_exposes_them() {
    assert_eq!(eval_with(RuntimeConfig::default(), r#"
        const bad = [], trap = {toString() { throw new RangeError() }};
        const el = document.body, fragment = document.createDocumentFragment();
        const id = Object.getOwnPropertyDescriptor(Element.prototype, 'id');
        for (const [fn, fake] of [[document.createElement, el], [document.createTextNode, el],
            [document.createElementNS, el], [document.getElementById, fragment],
            [document.querySelector, el], [el.querySelector, document], [el.querySelectorAll, fragment],
            [fragment.getElementById, document.createAttribute('x')], [fragment.querySelector, el],
            [el.matches, document], [el.closest, document], [el.getBoundingClientRect, document],
            [id.get, document], [id.set, document],
            [Object.getOwnPropertyDescriptor(Document.prototype, 'activeElement').get, el]]) {
            try { fn.call(fake, trap, trap); bad.push(fn.name) }
            catch (e) { if (!(e instanceof TypeError)) bad.push(fn.name + ':' + e.name) }
        }
        const root = document.createElement('div').attachShadow({mode:'open'});
        root.innerHTML = '<i id="x"></i>';
        if (root.getElementById('x') !== root.querySelector('i')) bad.push('shadow');
        const d = w.document, input = d.body.appendChild(document.createElement.call(d, 'input'));
        if (!(document.querySelectorAll.call(d, 'input') instanceof w.NodeList)) bad.push('list');
        input.focus();
        if (!d.hasFocus() || !document.hasFocus() || d.activeElement !== input || document.activeElement !== f)
            bad.push('focus');
        bad.join()
    "#), "");
}

#[test]
fn webidl_brands_precede_argument_conversion() {
    assert_eq!(eval_with(RuntimeConfig::default(), r#"
        const bad = [], trap = { [Symbol.toPrimitive]() { throw new RangeError() } };
        const setter = (ctor, k) => Object.getOwnPropertyDescriptor(ctor.prototype, k).set;
        for (const fn of [Headers.prototype.get, Headers.prototype.set, setter(URL, 'href'),
            URLSearchParams.prototype.has, MediaSource.prototype.addSourceBuffer, MediaSource.prototype.endOfStream,
            MediaSource.prototype.setLiveSeekableRange, setter(MediaSource, 'duration'),
            SourceBuffer.prototype.changeType, SourceBuffer.prototype.remove, setter(SourceBuffer, 'mode'),
            ...['timestampOffset', 'appendWindowStart', 'appendWindowEnd'].map(k => setter(SourceBuffer, k))]) {
            try { fn.call(new EventTarget(), trap, trap); bad.push(fn.name) }
            catch (e) { if (!(e instanceof TypeError)) bad.push(fn.name + ':' + e.name) }
        }
        let order = '';
        const name = { toString() { order += 'n'; return 'a' } }, value = { toString() { order += 'v'; return 'b' } };
        if (!URLSearchParams.prototype.has.call(new w.URLSearchParams('a=b'), name, value) || order !== 'nv')
            bad.push('params');
        bad.join()
    "#), "");
}

#[test]
fn tags_and_borrowed_methods_across_realms() {
    assert_eq!(eval_with(RuntimeConfig::default(), r#"
        const bad = [];
        for (const win of [window, w]) {
            const objects = {Window:win, Navigator:win.navigator, HTMLDocument:win.document,
                HTMLIFrameElement:win.document.createElement('iframe'), Screen:win.screen, Crypto:win.crypto,
                SubtleCrypto:win.crypto.subtle, Performance:win.performance, Storage:win.localStorage,
                MessageChannel:new win.MessageChannel(), URL:new win.URL('https://url.test/'),
                Request:new win.Request('https://url.test/'), Response:new win.Response('ok'),
                Headers:new win.Headers({x:'yes'}), AbortController:new win.AbortController(),
                MediaSource:new win.MediaSource()};
            objects.MessagePort = objects.MessageChannel.port1;
            for (const [name, obj] of Object.entries(objects)) {
                const tag = Object.prototype.toString.call(obj);
                if (tag !== '[object ' + name + ']' || !(obj instanceof win[name])) bad.push(name + tag);
            }
            if (URL.prototype.toString.call(objects.URL) !== 'https://url.test/'
                || Headers.prototype.get.apply(objects.Headers, ['x']) !== 'yes'
                || Request.prototype.clone.call(objects.Request).url !== objects.Request.url
                || Response.prototype.clone.call(objects.Response).status !== 200
                || Object.getOwnPropertyDescriptor(MediaSource.prototype, 'readyState').get.call(objects.MediaSource) !== 'closed')
                bad.push('borrowed');
            AbortController.prototype.abort.call(objects.AbortController);
            if (!objects.AbortController.signal.aborted) bad.push('abort');
        }
        bad.join()
    "#), "");
}

#[test]
fn inserted_frames_expose_their_initial_document_immediately() {
    all_true(&[
        r#"['', 'srcdoc', 'src'].every(attr => {
            const frame = document.createElement('iframe'), count = length;
            if (frame.contentWindow !== null || frame.contentDocument !== null) return false;
            if (attr) frame[attr] = attr === 'src' ? 'about:blank' : '<p>text</p>';
            document.body.appendChild(frame);
            const child = frame.contentWindow, doc = frame.contentDocument;
            return length === count + 1 && child === frames[count] && doc === child.document
                && doc.defaultView === child && child.frameElement === frame && child.parent === window
                && doc instanceof child.Document && child instanceof child.Window && child.length === 0;
        })"#,
    ]);
}

#[test]
fn global_properties_have_the_expected_types_in_both_realms() {
    all_true(&[
        r#"[window, w].every(win => {
            const n = win.navigator, d = win.document, s = win.screen;
            const opts = win.Intl.DateTimeFormat().resolvedOptions();
            return ['language','userAgent','platform','vendor'].every(k => typeof n[k] === 'string')
                && n.languages[0] === n.language && Object.isFrozen(n.languages)
                && n.plugins.length >= 0 && n.mimeTypes.length >= 0 && n.hardwareConcurrency > 0
                && n.maxTouchPoints >= 0 && n.webdriver === false && typeof n.onLine === 'boolean'
                && typeof n.cookieEnabled === 'boolean' && typeof n.pdfViewerEnabled === 'boolean'
                && !!n.mediaCapabilities && !!n.permissions && !!n.storage && !!n.clipboard
                && ['visibilityState','readyState','compatMode','contentType','cookie','referrer','domain']
                    .every(k => typeof d[k] === 'string')
                && d.characterSet === d.charset && d.charset === d.inputEncoding
                && d.currentScript === null && d.hidden === false && !!d.head && !!d.body && !!d.documentElement
                && d.scrollingElement === (d.compatMode === 'CSS1Compat' ? d.documentElement : d.body)
                && win.frames === win && win.self === win && win.window === win && win.top === window
                && d.defaultView === win && !!d.location && typeof d.hasFocus() === 'boolean'
                && typeof d.fullscreenEnabled === 'boolean' && typeof d.pictureInPictureEnabled === 'boolean'
                && !!d.fonts.ready && typeof d.fonts.status === 'string' && !!win.visualViewport
                && ['innerWidth','innerHeight','outerWidth','outerHeight','devicePixelRatio','length']
                    .every(k => typeof win[k] === 'number')
                && ['width','height','availWidth','availHeight','colorDepth','pixelDepth']
                    .every(k => typeof s[k] === 'number')
                && win.isSecureContext && typeof win.origin === 'string' && typeof win.crossOriginIsolated === 'boolean'
                && ['timeZone','locale','calendar','numberingSystem'].every(k => typeof opts[k] === 'string');
        })"#,
    ]);
    all_true_with(RuntimeConfig::chromium_macos(), &[
        "[window, w].every(win => win.navigator.deviceMemory > 0 && win.navigator.userAgentData.brands.length > 0)",
    ]);
    all_true_with(RuntimeConfig { accept_language: String::new(), ..RuntimeConfig::default() }, &[
        "[window, w].every(win => win.navigator.languages.length > 0 && win.navigator.languages[0] === win.navigator.language)",
    ]);
}

#[test]
fn callback_handles_belong_to_the_window_that_scheduled_them() {
    let config = RuntimeConfig { deterministic_clock: true, ..Default::default() };
    let mut page = PageSession::with_transport(Size::new(480., 320.), config, MockTransport::default());
    page.handle_command(PageCommand::LoadHtml {
        base_url: "https://timers.test/".into(), html: "<body><iframe></iframe>".into(),
    }, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, r#"
        const seen = [];
        const {setTimeout: timer, requestAnimationFrame: raf} = w;
        clearTimeout(timer.call(null, function() { seen.push(this === w ? 'timer' : 'wrong') }, 1));
        cancelAnimationFrame(raf(t => seen.push(t === 5 ? 'frame' : 'wrong')));
        w.clearInterval(timer(() => seen.push('cancelled'), 1));
        cancelAnimationFrame.call(w, raf(() => seen.push('cancelled')));
        fetch.call({}, {toString(){ throw new RangeError() }}).catch(e => seen.push(e.name));
        w.queueMicrotask.call(null, () => seen.push('microtask'));
        true
    "#), "true");
    page.advance_time(std::time::Duration::from_millis(5), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "seen.sort().join()"), "TypeError,frame,microtask,timer");
}

#[test]
fn a_sandboxed_window_keeps_its_document_and_selection_private() {
    let mut page = PageSession::with_transport(Size::new(480., 320.), RuntimeConfig::default(), MockTransport::default());
    page.handle_command(PageCommand::LoadHtml {
        base_url: "https://host.test/".into(), html: "<body><iframe sandbox srcdoc='<p>inner</p>'></iframe>".into(),
    }, &mut FixedTextMeasurer);
    page.advance_time(std::time::Duration::ZERO, true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, r#"
        const denied = fn => { try { fn(); return false } catch (e) { return e.name === 'SecurityError' } };
        [f.contentDocument === null, w === frames[0], denied(() => w.document),
         denied(() => getSelection.call(w)), denied(() => setTimeout.call(w, () => {})),
         denied(() => Object.getOwnPropertyDescriptor(window, 'performance').get.call(w))].join()
    "#), "true,true,true,true,true,true");
}
