#![forbid(unsafe_code)]
//! Child documents as first-class ones: what a frame leaves behind is freed unless script holds
//! it, and custom elements, `console`, `Selection`, `cookieStore` and `WebTransport` are each
//! window's own.

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(3);
const HOME: &str = "https://home.test/";

struct Tab {
    page: PageSession,
    console: Vec<(u8, String)>,
}

impl Tab {
    /// `HOME` with `body`, and `pages` at their paths.
    fn new(body: &str, pages: &[(&str, &str)], config: RuntimeConfig) -> Self {
        let mut mock = MockTransport::default();
        for (path, text) in std::iter::once(&("", body)).chain(pages) {
            let mut res = RawHttpResponse::new(200, text.as_bytes());
            let mime = if path.ends_with(".js") { "text/javascript" } else { "text/html" };
            res.headers.push(("Content-Type".into(), mime.into()));
            mock.insert("GET", &Url::parse(&format!("{HOME}{path}")).unwrap(), res);
        }
        let mut tab = Self { page: PageSession::with_transport(Size::new(800., 600.), config, mock), console: Vec::new() };
        tab.send(PageCommand::Navigate { url: HOME.into() });
        tab.idle();
        tab
    }

    fn keep(&mut self, events: Vec<RuntimeEvent>) -> Option<(bool, String)> {
        let mut result = None;
        for event in events {
            match event {
                RuntimeEvent::Page(PageEvent::Console { level, message }) => self.console.push((level, message)),
                RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => result = Some((ok, value)),
                _ => {}
            }
        }
        result
    }

    fn send(&mut self, command: PageCommand) -> Option<(bool, String)> {
        let events = self.page.handle_command(command, &mut FixedTextMeasurer);
        self.keep(events)
    }

    fn idle(&mut self) {
        let events = self.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
        self.keep(events);
    }

    fn eval(&mut self, source: &str) -> String {
        let (ok, value) = self.send(PageCommand::EvalJs { id: 1, source: source.into() }).expect("eval result");
        assert!(ok, "{value} while evaluating {source}");
        value
    }

    /// Evaluates `source`, then lets what it started finish.
    fn run(&mut self, source: &str) -> String {
        let value = self.eval(source);
        self.idle();
        value
    }

    /// Evaluates `source`, which adds or navigates frames, then lets each load the page its `src` names: only a frame
    /// in the page's own markup holds up the load that `idle` waits for.
    fn load_frames(&mut self, source: &str) {
        self.run(source);
        self.wait_for("[...document.querySelectorAll('iframe')].every(f => f.contentDocument.URL === f.src && f.contentDocument.readyState === 'complete')");
    }

    /// Lets the page run until `source` is true.
    fn wait_for(&mut self, source: &str) {
        let until = std::time::Instant::now() + WAIT;
        while self.eval(source) != "true" {
            assert!(std::time::Instant::now() < until, "timed out waiting for {source}: {:?}", self.console);
            self.page.tick(false, &mut FixedTextMeasurer);
            std::thread::yield_now();
        }
    }

    fn nodes(&self) -> usize { self.page.dom().node_count() }
}

/// A document of some four thousand nodes whose script ties the window, the document and its
/// nodes together: listeners, timers, an observer, a definition, a module's and a global's state.
fn app(index: &str) -> String {
    format!("<!doctype html><title>app {index}</title><style>.row {{ color: red }}</style><ul id=list hidden></ul><x-item id=item></x-item><script>
        const state = {{ rows: [], window }};
        class XItem extends HTMLElement {{ connectedCallback() {{ this.ready = true; state.item = this; }} }}
        customElements.define('x-item', XItem);
        for (let i = 0; i < 1000; i++) {{
            const row = document.createElement('li');
            row.className = 'row';
            row.innerHTML = '<b>' + i + '</b>';
            row.addEventListener('click', () => state.rows.push(row));
            row.firstChild.owner = state;
            list.append(row);
        }}
        addEventListener('resize', () => state.rows.length);
        document.addEventListener('keydown', e => state.last = e);
        setInterval(() => state.rows.length, 100000);
        requestIdleCallback(() => state.idle = true, {{ timeout: 100000 }});
        matchMedia('(min-width: 1px)').addEventListener('change', () => state.wide = true);
        new MutationObserver(() => state.seen = true).observe(list, {{ childList: true }});
        window.animation = list.animate([{{ opacity: 0 }}, {{ opacity: 1 }}], 1000000);
        performance.mark('made', {{ detail: state.rows }});
        window.answer = () => state.rows.length + 42;
    </script><script type=module>window.fromModule = () => state; import('/part.js').then(m => window.part = m);</script>")
}

const PART: &str = "export const own = [document, window]; export default function () { return own; }";

#[test]
fn replaced_and_navigated_frames_leave_the_node_count_flat() {
    let pages: Vec<(String, String)> = (0..2).map(|i| (format!("app{i}.html"), app(&i.to_string()))).collect();
    let mut routes: Vec<(&str, &str)> = pages.iter().map(|(p, t)| (&p[..], &t[..])).collect();
    routes.push(("part.js", PART));
    let mut tab = Tab::new("<!doctype html><body></body>", &routes, RuntimeConfig { max_dom_nodes: 20_000, ..Default::default() });
    let mut peaks = Vec::new();
    for round in 0..12 {
        // Every third round a new element, else the same one navigates on.
        tab.load_frames(&format!("if ({round} % 3 === 0) {{ document.querySelector('iframe')?.remove(); document.body.append(document.createElement('iframe')); }}
            document.querySelector('iframe').src = '/app{}.html'", round % 2));
        // A dynamic import holds up no load event.
        tab.wait_for("!!document.querySelector('iframe').contentWindow.part");
        let shown = tab.eval("(w => [w.document.title, w.answer?.(), w.list?.children.length, w.item?.ready, typeof w.part?.default].join())(document.querySelector('iframe').contentWindow)");
        assert_eq!(shown, format!("app {},42,1000,true,function", round % 2), "round {round}: {:?}", tab.console);
        peaks.push(tab.nodes());
    }
    let one = peaks[0];
    assert!(one > 3000, "the frame's document has several thousand nodes: {one}");
    assert!(peaks.iter().all(|&n| n <= one * 3), "at most the last two documents wait to be freed: {peaks:?}");
    assert!(peaks[6..].iter().max() <= peaks[..6].iter().max(), "the count stays flat: {peaks:?}");
}

#[test]
fn a_removed_frames_document_goes_with_its_window_listeners_ports_and_queries() {
    let html = "<!doctype html><ul id=list></ul><script>
        const state = { rows: list.getElementsByTagName('li'), cells: document.getElementsByClassName('cell') }, { port1, port2 } = new MessageChannel();
        list.innerHTML = '<li><b class=cell>1</b></li>'.repeat(500);
        list.firstChild.getElementsByTagName('b')[0].owner = state;
        for (const port of [port1, port2]) port.onmessage = () => state.heard = document;
        port1.postMessage(1);
        addEventListener('resize', () => state.rows.length);
    </script>";
    let mut tab = Tab::new("<!doctype html><body></body>", &[("app.html", html)], RuntimeConfig { max_dom_nodes: 8_000, ..Default::default() });
    // Elements made beforehand: no frame takes the id of one that went, which would clear what is left of it.
    tab.eval("var next = Array.from({ length: 10 }, () => Object.assign(document.createElement('iframe'), { src: '/app.html' })); 0");
    let mut left = Vec::new();
    for _ in 0..10 {
        tab.load_frames("document.body.append(next.pop())");
        assert_eq!(tab.eval("frames[0].document.querySelectorAll('li').length"), "500", "{:?}", tab.console);
        tab.run("document.querySelector('iframe').remove()");
        left.push(tab.nodes());
    }
    assert!(left.iter().all(|&n| n < 5_000), "the documents go: {left:?}");
}

#[test]
fn script_that_holds_an_old_document_window_or_node_reads_it_unchanged() {
    let (first, second) = (app("held"), app("next"));
    let mut tab = Tab::new("<!doctype html><iframe src='/held.html'></iframe><iframe src='/held.html'></iframe>",
        &[("held.html", &first), ("next.html", &second), ("part.js", PART)], Default::default());
    tab.wait_for("[...document.querySelectorAll('iframe')].every(f => f.contentWindow.part)");
    tab.eval("const [a, b] = document.querySelectorAll('iframe');
        var doc = a.contentDocument, answer = a.contentWindow.answer, gone = b.contentWindow, row = b.contentDocument.querySelector('li:nth-child(7)'); 0");
    tab.load_frames("b.remove(); a.src = '/next.html'");
    // Enough windows come and go for several releases.
    for _ in 0..4 { tab.load_frames("document.querySelectorAll('iframe')[1]?.remove(); document.body.append(Object.assign(document.createElement('iframe'), { src: '/next.html' }))"); }
    let old = "[doc.title, doc.querySelectorAll('li').length, doc.defaultView, answer(), doc.querySelector('#item').ready,
        doc.querySelector('b').owner.rows.length, doc.createElement('p') instanceof HTMLElement, doc.location].join()";
    assert_eq!(tab.eval(old), "app held,1000,,42,true,0,false,");
    assert_eq!(tab.eval("[gone.document.title, gone.answer(), gone.closed, gone.part.default()[0] === gone.document, gone.fromModule().window.document === gone.document,
        gone.Array !== Array, new gone.Array(3).length, gone.eval('state.rows.length'), gone.parent].join()"), "app held,42,true,true,true,true,3,0,");
    assert_eq!(tab.eval("row.click(); var before = gone.answer(); row.firstChild.owner.rows.push(row);
        [row.textContent, row.ownerDocument.title, row.getRootNode() === gone.document, before, gone.answer(), row.nextSibling.localName].join()"),
        "6,app held,true,42,43,li", "its functions run, its listeners do not");
    let held = tab.nodes();
    tab.eval("doc = answer = gone = row = null");
    for _ in 0..4 { tab.load_frames("document.querySelectorAll('iframe')[1]?.remove(); document.body.append(Object.assign(document.createElement('iframe'), { src: '/next.html' }))"); }
    assert!(tab.nodes() + 6000 < held, "both go once nothing holds them: {held} -> {}", tab.nodes());
}

#[test]
fn custom_elements_are_connected_in_a_frames_document() {
    let define = "class El extends HTMLElement { static observedAttributes = ['a'];
        constructor() { super(); (window.log ||= []).push('made'); }
        connectedCallback() { log.push('in'); } disconnectedCallback() { log.push('out'); } attributeChangedCallback(n, o, v) { log.push(n + v); } };
        customElements.define('x-el', El);";
    let parsed = format!("<!doctype html><body><script>{define}</script><x-el a=1></x-el>");
    let late = format!("<!doctype html><body><x-el></x-el><template id=t><x-el></x-el></template><script>log = []; {define}</script>");
    let mut tab = Tab::new("<!doctype html><iframe src='/parsed.html'></iframe><iframe src='/late.html'></iframe>",
        &[("parsed.html", &parsed), ("late.html", &late)], Default::default());
    tab.eval("var [p, l] = [...document.querySelectorAll('iframe')].map(f => f.contentWindow); 0");
    assert_eq!(tab.eval("p.log.splice(0).join()"), "made,a1,in", "made by the parser");
    assert_eq!(tab.eval("l.log.splice(0).join()"), "made,in", "upgraded by a later definition; a template's content is not");
    let steps = "(w => { const d = w.document, e = d.createElement('x-el'); d.body.append(e); e.setAttribute('a', 2); d.body.prepend(e); e.remove(); return w.log.splice(0).join(); })";
    assert_eq!(tab.eval(&format!("{steps}(p)")), "made,in,a2,out,in,out");
    assert_eq!(tab.eval("(w => { const c = w.document.importNode(w.t.content, true); w.document.body.append(c); return w.log.splice(0).join(); })(l)"), "made,in",
        "importing a template's content upgrades it for the frame's document");
    assert_eq!(tab.eval("(w => { w.document.body.innerHTML = '<x-el a=3></x-el>'; return w.log.splice(0).join(); })(p)"), "made,a3,in,out");
    assert_eq!(tab.eval("[typeof customElements.get('x-el'), document.createElement('x-el') instanceof HTMLElement, window.log].join()"), "undefined,true,",
        "the page's registry has no such element");
}

#[test]
fn a_custom_element_takes_reactions_once_its_constructor_returned() {
    let mut tab = Tab::new("<!doctype html><title>page</title><body><x-up a=1></x-up><iframe srcdoc='<title>frame</title><body>'></iframe><script>
        var log = [], note = name => (...a) => log.push(name + a.map(v => v?.title ?? v).join('/'));
        class Up extends HTMLElement {
            static observedAttributes = ['a'];
            constructor() { super(); this.setAttribute('a', 2); this.remove(); document.body.append(this); log.push('made'); }
        }
        Object.assign(Up.prototype, { connectedCallback: note('in'), disconnectedCallback: note('out'), attributeChangedCallback: note('attr ') });
        customElements.define('x-up', Up);
        class Ad extends HTMLElement {}
        Ad.prototype.adoptedCallback = note('to ');
        customElements.define('x-ad', Ad);
        onerror = (text, file, line, column, e) => { log.push('page ' + e.name); return true; };</script>", &[], Default::default());
    assert_eq!(tab.eval("log.splice(0).join()"), "made,attr a//1/,in", "what the constructor did to the element queued nothing");
    tab.eval("var w = frames[0], d = w.document; w.onerror = (text, file, line, column, e) => { log.push('frame ' + e.message); return true; }; 0");
    assert_eq!(tab.eval("d.body.append(document.createElement('x-ad')); log.splice(0).join()"), "to page/frame");
    assert_eq!(tab.eval("w.customElements.define('x-bad', new w.Function('throw new Error(1)')); [d.createElement('x-bad') instanceof w.HTMLUnknownElement, log.splice(0)].join()"),
        "true,frame 1", "what a constructor throws goes to its own window");
    assert_eq!(tab.eval("customElements.define('x-id', class extends HTMLElement { constructor() { super(); this.id = 'i'; } });
        [document.createElement('x-id') instanceof HTMLUnknownElement, log.splice(0)].join()"), "true,page NotSupportedError");
    let adopt = "(name, to) => { const first = document.createElement(name + '-first'), next = document.createElement(name), both = document.createDocumentFragment();
        customElements.define(name + '-first', class extends HTMLElement { connectedCallback() { to.append(next); } });
        const Next = class extends HTMLElement {}; customElements.define(name, Next);
        both.append(first, next); document.body.append(both); return [next instanceof Next, log.splice(0)].join(); }";
    assert_eq!(tab.eval(&format!("({adopt})('x-one', d.body)")), "false,page TypeError", "the other window's registry has no such class");
    assert_eq!(tab.eval(&format!("({adopt})('x-two', document.implementation.createHTMLDocument().body)")), "true,", "a document without a window has no registry");
    assert_eq!(tab.eval("customElements.define('a-\u{d7}!', class extends HTMLElement {}); try { customElements.define('a-B', class extends HTMLElement {}) } catch (e) { e.name }"), "SyntaxError");
}

#[test]
fn a_frames_console_is_its_own_and_reaches_the_host() {
    let mut tab = Tab::new("<!doctype html><iframe srcdoc='<script>
        console.assert(true, \"fine\"); console.assert(false, \"broken\"); console.table([1]); console.count(); console.count();
        console.group(\"g\"); console.log(\"inside\"); console.time(\"t\"); console.timeEnd(\"t\"); console.warn(\"%s!\", \"careful\"); </script>'></iframe>",
        &[], Default::default());
    let lines: Vec<&str> = tab.console.iter().map(|(_, t)| t.as_str()).collect();
    for expected in ["Assertion failed: broken", "default: 1", "default: 2", "g", "  inside", "  careful!"] {
        assert!(lines.contains(&expected), "{expected}: {lines:?}");
    }
    assert!(lines.iter().any(|l| l.starts_with("  t: ")) && !lines.iter().any(|l| l.contains("fine")), "{lines:?}");
    tab.console.clear();
    tab.eval("console.count(); console.log('outside'); 0");
    assert_eq!(tab.console.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(), ["default: 1", "outside"], "the page counts and indents for itself");
    assert_eq!(tab.eval("(w => [w.console !== console, Object.prototype.toString.call(w.console), w.console.log instanceof w.Function].join())(document.querySelector('iframe').contentWindow)"),
        "true,[object console],true");
}

#[test]
fn secure_windows_have_a_cookie_store_and_transports_of_their_own() {
    let mut tab = Tab::new("<!doctype html><iframe src='/sub/page.html'></iframe><iframe srcdoc='<p>'></iframe>
        <iframe sandbox=allow-scripts srcdoc='<script>cookieStore.onchange = () => {}; cookieStore.getAll().catch(e => console.log(e.name));
            cookieStore.set(\"b\", 1).catch(e => console.log(e.name))</script>'></iframe>", &[("sub/page.html", "<!doctype html><p>")], Default::default());
    assert_eq!(tab.console.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(), ["SecurityError", "SecurityError"], "a sandboxed window has no cookies");
    tab.eval("var [w, s] = [...document.querySelectorAll('iframe')].map(f => f.contentWindow); var seen = []; 0");
    assert_eq!(tab.eval("[w, s].map(f => [f.cookieStore instanceof f.CookieStore, f.cookieStore === f.cookieStore, f.CookieStore !== CookieStore,
        f.cookieStore instanceof f.EventTarget, new f.WebTransportError('m') instanceof f.DOMException, f.WebTransport !== WebTransport].join()).join(' ')"),
        "true,true,true,true,true,true true,true,true,true,true,true");
    assert_eq!(tab.eval("[w.CookieStore.prototype.get, WebTransport].join()"),
        "function get() { [native code] },function WebTransport() { [native code] }");
    assert_eq!(tab.eval("Object.getOwnPropertyNames(window).filter(n => /^[A-Z]/.test(n) && !(n in w)).join()"), "", "no interface is missing from a frame");
    tab.run("w.cookieStore.set('a', '1').then(() => Promise.all([cookieStore, s.cookieStore, w.cookieStore].map(c => c.get('a')))).then(all => seen.push(...all.map(c => c?.value)), e => seen.push(e.name))");
    assert_eq!(tab.eval("seen.splice(0).join()"), "1,1,1", "windows of one origin share the jar, a srcdoc document its creator's");
    tab.run("w.history.pushState(null, '', '/elsewhere');
        Promise.allSettled(['/sub/page.html', '/elsewhere'].map(url => w.cookieStore.get({ name: 'a', url }))).then(r => seen.push(...r.map(r => r.value?.value ?? r.reason.name)))");
    assert_eq!(tab.eval("seen.splice(0).join()"), "1,TypeError", "the store keeps to the URL its document was made with");
    tab.run("new Worker(URL.createObjectURL(new Blob(['postMessage([typeof WebTransport, typeof CookieStore, typeof cookieStore].join())']))).onmessage = e => seen.push(e.data)");
    let start = std::time::Instant::now();
    while tab.eval("seen.length") == "0" && start.elapsed() < WAIT { tab.idle(); }
    assert_eq!(tab.eval("seen.join()"), "function,undefined,undefined", "a dedicated worker has transports and no store");
}

#[test]
fn each_document_has_its_own_selection() {
    let inner = "<!doctype html><p id=p>one two</p><div id=ed contenteditable>edit</div><script>
        var seen = []; document.onselectionchange = () => seen.push('change');</script>";
    let mut tab = Tab::new("<!doctype html><p id=q>outside</p><iframe src='/inner.html'></iframe><script>
        var seen = []; document.onselectionchange = () => seen.push('change');</script>", &[("inner.html", inner)], Default::default());
    tab.eval("var f = document.querySelector('iframe'), w = f.contentWindow, d = w.document, own = getSelection(), theirs = d.getSelection(); 0");
    assert_eq!(tab.eval("[theirs === w.getSelection(), theirs !== own, theirs instanceof w.Selection, own instanceof Selection,
        document.implementation.createHTMLDocument().getSelection()].join()"), "true,true,true,true,");
    tab.eval("own.setBaseAndExtent(q.firstChild, 7, q.firstChild, 3); var r = d.createRange(); r.selectNodeContents(w.p); getSelection().removeAllRanges(); own.addRange(r)");
    assert_eq!(tab.eval("[own.rangeCount, theirs.rangeCount].join()"), "0,0", "a range of another document is not for this one");
    tab.eval("own.setBaseAndExtent(q.firstChild, 7, q.firstChild, 3); theirs.addRange(r)");
    let state = "[own, theirs].map(s => [s, s.rangeCount, s.type, s.anchorNode.data, s.anchorOffset, s.focusOffset].join()).join(' ')";
    assert_eq!(tab.eval("[theirs.getRangeAt(0) === r, theirs.anchorNode === w.p, theirs.containsNode(w.p.firstChild), own.containsNode(w.p.firstChild)].join()"), "true,true,true,false");
    tab.eval("theirs.collapse(w.p.firstChild, 0); theirs.extend(w.p.firstChild, 3)");
    assert_eq!(tab.eval(state), "side,1,Range,outside,7,3 one,1,Range,one two,0,3");
    tab.eval("own.collapse(w.p, 0)");
    assert_eq!(tab.eval(state), "side,1,Range,outside,7,3 one,1,Range,one two,0,3", "nor is a node of another document");
    tab.eval("theirs.selectAllChildren(w.ed); d.execCommand('insertText', false, 'new')");
    assert_eq!(tab.eval("[w.ed.textContent, w.ed.isContentEditable, w.seen, theirs.anchorOffset, own].join()"), "new,true,change,3,side", "a command edits where its document's selection is");
    tab.eval("w.ed.focus(); theirs.collapse(w.ed.firstChild, 0)");
    tab.send(PageCommand::Input(makepad_web_types::WebInputEvent::TextInput { text: "re".into() }));
    assert_eq!(tab.eval("[w.ed.textContent, w.seen.length, seen.length, own].join()"), "renew,2,0,side", "typing goes to the focused document's");
    tab.eval("d.designMode = 'on'");
    assert_eq!(tab.eval("[d.designMode, document.designMode, w.p.isContentEditable, q.isContentEditable].join()"), "on,off,true,false");
    assert_eq!(tab.eval("try { Selection.prototype.toString.call({}) } catch (e) { e.name }"), "TypeError");
    assert_eq!(tab.eval("f.remove(); [d.getSelection(), theirs.toString !== undefined, own].join()"), ",true,side", "a document without a window has none");
}

#[test]
fn elements_in_frames_answer_from_their_own_layout_and_styles() {
    let inner = "<!doctype html><style>#t { --own: 1 } .gone { display: none }</style><div id=t>a<span class=gone id=g>hidden</span>b</div>
        <img id=i src='/none.png' style='display: block; width: 50px; height: 20px'><dialog id=m>hello</dialog><input id=n>";
    let mut tab = Tab::new("<!doctype html><iframe src='/inner.html'></iframe>", &[("inner.html", inner)], Default::default());
    tab.eval("var w = document.querySelector('iframe').contentWindow; 0");
    assert_eq!(tab.eval("[w.t.checkVisibility(), w.g.checkVisibility(), w.t.innerText, w.i.width, [...w.getComputedStyle(w.t)].includes('--own')].join()"), "true,false,ab,50,true");
    assert_eq!(tab.eval("w.m.showModal(); [w.m.open, w.m.matches(':modal'), w.m.checkVisibility()].join()"), "true,true,true");
    tab.run("w.m.close(); w.n.focus(); w.t.append('c')");
    assert_eq!(tab.eval("w.document.activeElement.id"), "n", "a control in a frame keeps the focus");
}

/// An object that keeps the number of its realm and nothing else of it: a later window must not be taken for its own.
#[test]
fn objects_without_a_prototype_still_belong_to_the_window_that_made_them() {
    let next = app("next");
    for (make, read, expected) in [
        ("new w.DOMParser()", "DOMParser.prototype.parseFromString.call(old, '<p>', 'text/html').URL", format!("{HOME}first.html")),
        ("new w.ReadableStream({ start(c) { Object.setPrototypeOf(c, null); } })",
            "var reader = ReadableStream.prototype.getReader.call(old); [window, now].map(w => reader instanceof w.ReadableStreamDefaultReader).join()", "false,false".into()),
    ] {
        let mut tab = Tab::new("<!doctype html><iframe src='/first.html'></iframe>",
            &[("first.html", "<!doctype html><title>first</title>"), ("next.html", &next), ("part.js", PART)], Default::default());
        tab.eval(&format!("var w = document.querySelector('iframe').contentWindow, old = {make}; Object.setPrototypeOf(old, null); w = null"));
        for _ in 0..4 { tab.load_frames("document.querySelector('iframe').remove(); document.body.append(Object.assign(document.createElement('iframe'), { src: '/next.html' }))"); }
        assert_eq!(tab.eval(&format!("var now = document.querySelector('iframe').contentWindow; {read}")), expected, "{make}");
    }
}
