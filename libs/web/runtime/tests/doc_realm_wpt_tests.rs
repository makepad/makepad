//! A document made outside a browsing context belongs to the realm of whatever
//! made it, and a static `NodeList` reads `length` through its prototype.

#![forbid(unsafe_code)]

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

/// A page with one `about:blank` frame, `f`, whose window is `w`.
fn page() -> PageSession {
    let mut page = PageSession::with_transport(Size::new(480., 320.), RuntimeConfig::default(), MockTransport::default());
    let load = PageCommand::LoadHtml { base_url: "https://example.com/".into(), html: "<body><iframe></iframe>".into() };
    page.handle_command(load, &mut FixedTextMeasurer);
    eval(&mut page, "var f = document.querySelector('iframe'), w = f.contentWindow");
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    let (ok, value) = events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => Some((ok, value)),
        _ => None,
    }).expect("evaluation result");
    assert!(ok, "{source}: {value}");
    value
}

fn all_true(page: &mut PageSession, checks: &[&str]) {
    let script = format!("[{}].map((ok, i) => ok === true ? '' : i + ':' + ok).filter(String).join()", checks.join(","));
    assert_eq!(eval(page, &script), "", "{checks:?}");
}

#[test]
fn documents_belong_to_the_realm_that_made_them() {
    let mut page = page();
    eval(&mut page, "var impl = f.contentDocument.implementation, source = '<p>x</p>';
        var made = {
            html: impl.createHTMLDocument('t'),
            xml: impl.createDocument(null, 'root'),
            constructed: new w.Document(),
            parsed: new w.DOMParser().parseFromString(source, 'text/html'),
            parsedXml: new w.DOMParser().parseFromString('<a/>', 'text/xml'),
            unsafe: w.Document.parseHTMLUnsafe(source),
            copy: impl.createHTMLDocument().cloneNode(true),
        };
        var docs = Object.values(made)");
    all_true(&mut page, &[
        "docs.every(d => d instanceof w.Document && !(d instanceof Document))",
        "made.xml instanceof w.XMLDocument",
        "made.html.body instanceof w.HTMLBodyElement",
        "made.unsafe.URL === 'about:blank' && made.unsafe.baseURI === 'about:blank'",
        "Document.parseHTMLUnsafe(source).documentURI === 'about:blank'",
        "(() => { try { made.unsafe.open('', '', ''); } catch (e) { return e.name === 'InvalidAccessError'; } })()",
        "made.html.createElement('div') instanceof w.HTMLDivElement",
        "docs.every(d => d.createRange() instanceof w.Range)",
        "docs.every(d => d.implementation instanceof w.DOMImplementation)",
        "impl.createDocumentType('a', '', '') instanceof w.DocumentType",
        "(() => { const t = made.html.createElement('template'); return t.content.ownerDocument instanceof w.Document })()",
    ]);
    // The page's own factories stay in the page's realm, also when run from the frame's script.
    all_true(&mut page, &[
        "document.implementation.createHTMLDocument() instanceof Document",
        "new Document() instanceof Document",
        "new DOMParser().parseFromString(source, 'text/html') instanceof Document",
        "w.eval('parent.document.implementation.createHTMLDocument()') instanceof Document",
    ]);
}

#[test]
fn fragment_context_keeps_mathml_integration_points_and_html_namespaces() {
    let mut page = page();
    eval(&mut page, r#"const math = 'http://www.w3.org/1998/Math/MathML', html = 'http://www.w3.org/1999/xhtml';
        const el = document.createElementNS(math, 'annotation-xml');
        el.innerHTML = '<style><img></style>'"#);
    all_true(&mut page, &["el.childNodes.length === 2", "el.firstChild.namespaceURI === math", "el.lastChild.namespaceURI === html"]);
    eval(&mut page, r#"el.setAttribute('encoding','TEXT/HTML'); el.innerHTML = '<style><img></style>';
        const root = document.implementation.createDocument(null, 'root').documentElement;
        root.setHTMLUnsafe('<div><br><span>child')"#);
    all_true(&mut page, &[
        "el.childNodes.length === 1 && el.firstChild.namespaceURI === html",
        "el.firstChild.textContent === '<img>'",
        "root.firstChild.namespaceURI === html",
        r#"root.innerHTML === '<div xmlns="http://www.w3.org/1999/xhtml"><br /><span>child</span></div>'"#,
    ]);
}

#[test]
fn template_fragment_attributes_reflect_without_changing_inert_contents() {
    let mut page = page();
    eval(&mut page, "var t = document.createElement('template'); t.innerHTML = '<script>window.seen=1</script>'; \
        t.htmlFor = 'marker'; t.setAttribute('sanitize', 'unsafe'); document.body.append(t)");
    all_true(&mut page, &[
        "t.getAttribute('for') === 'marker' && t.sanitize === 'unsafe'",
        "t.content.firstChild.localName === 'script' && window.seen === undefined",
    ]);
}

#[test]
fn document_phase_promises_have_stable_identity_and_follow_readiness_events() {
    let mut page = page();
    eval(&mut page, r#"var d = w.document, original = d.loaded, steps = [];
        d.open();
        const parsed = d.parsed, content = d.contentLoaded, loaded = d.loaded;
        d.addEventListener('readystatechange', () => steps.push(d.readyState));
        d.addEventListener('DOMContentLoaded', () => steps.push('dcl'));
        w.addEventListener('load', () => steps.push('load'));
        parsed.then(() => steps.push('parsed'));
        content.then(() => steps.push('content'));
        loaded.then(() => steps.push('loaded'))"#);
    page.collect_garbage();
    all_true(&mut page, &["original !== loaded", "loaded instanceof w.Promise", "steps.length === 0"]);
    eval(&mut page, "d.close()");
    assert_eq!(eval(&mut page, "steps.join()"), "interactive,parsed,dcl,content,complete,loaded,load");
    all_true(&mut page, &["d.parsed === parsed", "d.contentLoaded === content", "d.loaded === loaded"]);
}

#[test]
fn reopening_during_dom_content_loaded_settles_only_the_original_content_promise() {
    let mut page = page();
    eval(&mut page, r#"var d = w.document, log = [];
        d.open();
        d.loaded.then(() => log.push('stale'));
        d.contentLoaded.then(() => log.push('original'));
        d.addEventListener('DOMContentLoaded', () => {
            d.open();
            d.parsed.then(() => log.push('parsed'));
            d.contentLoaded.then(() => log.push('content'));
            d.loaded.then(() => log.push('loaded'));
        });
        d.close()"#);
    assert_eq!(eval(&mut page, "[d.readyState, ...log].join()"), "loading,original");
    eval(&mut page, "d.close()");
    assert_eq!(eval(&mut page, "log.join()"), "original,parsed,content,loaded");
}

#[test]
fn opening_a_document_resets_its_mode_but_keeps_its_window() {
    let mut page = page();
    eval(&mut page, "var d = w.document, bar = w.locationbar, initial = d.compatMode; d.open()");
    all_true(&mut page, &[
        "initial === 'BackCompat' && d.compatMode === 'CSS1Compat'",
        "bar === w.locationbar && bar instanceof w.BarProp && !(bar instanceof BarProp)",
        "d.URL === document.URL",
    ]);
    eval(&mut page, "d.write('<p>new'); d.close()");
    all_true(&mut page, &["d.compatMode === 'BackCompat'", "w.document === d && d.body.textContent === 'new'"]);
}

#[test]
fn closing_a_written_frame_finishes_only_its_current_parser() {
    let mut page = page();
    eval(&mut page, "var d = w.document, order = [];
        f.addEventListener('load', () => order.push('frame:' + d.body.textContent));
        d.open(); d.write('discarded'); d.close();
        d.open(); d.write('kept');
        d.addEventListener('readystatechange', () => order.push(d.readyState));
        d.addEventListener('DOMContentLoaded', () => order.push('parsed'));
        w.addEventListener('load', () => order.push('window'));
        d.close(); d.close()");
    assert_eq!(eval(&mut page, "order.join()"), "interactive,parsed,complete,window,frame:kept");
}

#[test]
fn reopening_a_frame_from_its_load_listener_does_not_repeat_the_event() {
    let mut page = page();
    eval(&mut page, "var d = w.document, calls = 0;
        f.onload = () => {
            if (++calls === 1) { d.open(); d.write('replacement'); d.close(); }
        };
        d.open(); d.write('original'); d.close()");
    assert_eq!(eval(&mut page, "[calls, d.readyState, d.body.textContent].join()"), "1,complete,replacement");
    eval(&mut page, "d.open(); d.write('later'); d.close()");
    assert_eq!(eval(&mut page, "[calls, d.body.textContent].join()"), "2,later");
}

#[test]
fn a_document_keeps_its_realm_after_its_wrapper_is_collected() {
    let mut page = page();
    eval(&mut page, "var body = w.document.implementation.createHTMLDocument().body");
    page.collect_garbage();
    all_true(&mut page, &["body.ownerDocument instanceof w.Document"]);
}

#[test]
fn host_promises_use_the_active_realm_and_survive_collection() {
    let mut page = page();
    eval(&mut page, r#"
        function poison() { throw new Error('page replacement'); }
        Promise.withResolvers = w.Promise.withResolvers = poison;
        const outer = new Blob(['outer']).text();
        const inner = new w.Blob(['inner']).text();
        const bad = w.Blob.prototype.text.call({});
        const results = [];
        outer.then(v => results.push(v));
        inner.then(v => results.push(v));
        bad.catch(e => results.push(e.name));
    "#);
    page.collect_garbage();
    all_true(&mut page, &[
        "Object.getPrototypeOf(outer) === Promise.prototype",
        "Object.getPrototypeOf(inner) === w.Promise.prototype",
        "Object.getPrototypeOf(bad) === w.Promise.prototype",
        "results.sort().join() === 'TypeError,inner,outer'",
    ]);
}

#[test]
fn range_errors_come_from_the_documents_window() {
    let mut page = page();
    eval(&mut page, "var made = f.contentDocument.implementation.createHTMLDocument();
        var thrown = run => { try { run(); return 'no error' } catch (e) {
            return e.name + ' ' + (e instanceof w.DOMException) + ' ' + (e instanceof DOMException) } };
        var range = made.createRange(); range.selectNodeContents(made.body)");
    assert_eq!(eval(&mut page, "thrown(() => range.insertNode(made))"), "HierarchyRequestError true false");
    assert_eq!(eval(&mut page, "thrown(() => range.surroundContents(made.implementation.createDocumentType('a', '', '')))"),
        "InvalidNodeTypeError true false");
}

#[test]
fn static_node_list_length_comes_from_the_prototype() {
    let mut page = page();
    eval(&mut page, "document.body.insertAdjacentHTML('beforeend', '<i></i>'.repeat(4));
        var list = () => document.querySelectorAll('i'), last = l => Array.prototype.indexOf.call(l, l[3])");
    all_true(&mut page, &[
        "!Object.prototype.hasOwnProperty.call(list(), 'length')",
        "list().length === 4 && list().item(3) === list()[3] && list().item(4) === null",
        "[...list()].length === 4 && Array.from(list()).length === 4 && list() instanceof NodeList",
        "document.createElement('div').querySelectorAll('i').length === 0",
        "w.document.querySelectorAll('body') instanceof w.NodeList && w.document.querySelectorAll('body').length === 1",
        "(() => { const l = list(); Object.setPrototypeOf(l, { get length() { return 2 } }); return l.length === 2 && last(l) === -1 })()",
    ]);
    eval(&mut page, "var held = list(), read = o => o.length");
    all_true(&mut page, &[
        "Array.from({length: 100}, () => read(held)).every(x => x === 4)",
        "(() => { const live = document.createElement('p').childNodes; return read(live) === 0 })()",
        "(() => { const l = list(); read(l); Object.defineProperty(l, 'length', {get: () => 1}); return read(l) === 1 })()",
        "(() => { const l = list(); read(l); Object.setPrototypeOf(l, {get length() { return 7 }}); return read(l) === 7 })()",
    ]);
    eval(&mut page, "Object.defineProperty(NodeList.prototype, 'length', { get() { return 2 } })");
    all_true(&mut page, &["read(held) === 2", "held.length === 2 && last(held) === -1", "held[3].tagName === 'I'"]);
}

#[test]
fn web_interfaces_have_realm_local_prototypes_and_constructor_lengths() {
    let mut page = page();
    eval(&mut page, r#"
        const interfaces = [
            ["Document", "Node", 0], ["NodeRange", "AbstractRange", 0],
            ["Range", "NodeRange", 0], ["StaticRange", "NodeRange", 1],
            ["WheelEvent", "MouseEvent", 1], ["File", "Blob", 2],
            ["PromiseRejectionEvent", "Event", 2], ["FormDataEvent", "Event", 2],
            ["FontFaceSetLoadEvent", "Event", 1], ["HTMLInputElement", "HTMLElement", 0],
            ["RadioNodeList", "NodeList", 0], ["IDBVersionChangeEvent", "Event", 1],
            ["IDBOpenDBRequest", "IDBRequest", 0]
        ];
        function mismatches(realm) {
            const errors = [];
            for (const [name, parent, length] of interfaces) {
                const ctor = realm[name], base = realm[parent];
                if (ctor.length !== length) errors.push(name + ".length=" + ctor.length);
                if (ctor.name !== name) errors.push(name + ".name=" + ctor.name);
                if (ctor.prototype.constructor !== ctor) errors.push(name + ".prototype.constructor");
                if (Object.getPrototypeOf(ctor) !== base) errors.push(name + " parent");
                if (Object.getPrototypeOf(ctor.prototype) !== base.prototype) errors.push(name + " base prototype");
            }
            return errors.join(", ");
        }
    "#);
    assert_eq!(eval(&mut page, "mismatches(window)"), "");
    assert_eq!(eval(&mut page, "mismatches(w)"), "");
    all_true(&mut page, &[
        "interfaces.every(([name]) => w[name] !== window[name] && w[name].prototype !== window[name].prototype)",
        "new w.WheelEvent('scroll') instanceof w.UIEvent",
        "new w.URL('https://example.com/') instanceof w.URL",
        "(() => { try { new Node(); } catch (e) { return e instanceof TypeError; } })()",
    ]);
}

#[test]
fn elements_select_their_interface_by_namespace_and_tag_in_both_realms() {
    let mut page = page();
    eval(&mut page, r#"
        function elementInterfaces(win) {
            const doc = win.document;
            const html = tag => doc.createElement(tag);
            const svg = tag => doc.createElementNS('http://www.w3.org/2000/svg', tag);
            return [
                html('a') instanceof win.HTMLAnchorElement,
                ['h1','h3','h6'].every(tag => html(tag) instanceof win.HTMLHeadingElement),
                html('video') instanceof win.HTMLMediaElement,
                html('tbody') instanceof win.HTMLTableSectionElement,
                html('x-tag') instanceof win.HTMLElement,
                html('nosuchtag') instanceof win.HTMLUnknownElement,
                svg('a') instanceof win.SVGAElement,
                svg('path') instanceof win.SVGGeometryElement,
                svg('feFuncA') instanceof win.SVGComponentTransferFunctionElement,
                svg('textPath') instanceof win.SVGTextContentElement,
                Object.getPrototypeOf(svg('fefunca')) === win.SVGElement.prototype,
                Object.getPrototypeOf(doc.createElementNS('urn:test', 'path')) === win.Element.prototype
            ].map((ok, i) => ok ? '' : String(i)).filter(Boolean).join(',');
        }
    "#);
    assert_eq!(eval(&mut page, "elementInterfaces(window)"), "");
    assert_eq!(eval(&mut page, "elementInterfaces(w)"), "");
}
