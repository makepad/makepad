//! DOM conformance: event dispatch, node namespace lookups, `Attr` names and
//! WHATWG encoding labels.
#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::charset::{decode_with, decode_with_fatal, from_label};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};
use std::time::Duration;

const URL: &str = "https://app.example/";

fn page(content_type: &str, html: &str) -> PageSession {
    let mut mock = MockTransport::default();
    let mut response = RawHttpResponse::new(200, html.as_bytes().to_vec());
    response.headers = vec![("content-type".into(), content_type.into())];
    mock.insert("GET", &Url::parse(URL).unwrap(), response);
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), mock);
    page.handle_command(PageCommand::Navigate { url: URL.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(5));
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
        RuntimeEvent::Page(PageEvent::EvalResult { ok: false, value, .. }) => panic!("JS threw {value}\nsource:\n{source}"),
        _ => None,
    }).expect("EvalResult")
}

#[test]
fn redispatch_passive_and_disabled_elements() {
    let mut p = page("text/html", "<!doctype html><body></body>");
    let got = eval(&mut p, r#"
        const el = document.body.appendChild(document.createElement('div'));
        const log = [];
        let inner;
        el.addEventListener('x', e => {
            try { el.dispatchEvent(e) } catch (error) { inner = error.name }
            e.stopPropagation();
        }, {once: true});
        const e = new Event('x', {bubbles: true, cancelable: true});
        el.dispatchEvent(e);
        log.push(inner, e.eventPhase, e.currentTarget, e.cancelBubble);
        document.body.addEventListener('x', () => log.push('bubbled'), {once: true});
        el.dispatchEvent(e);

        const passive = ev => { ev.preventDefault(); ev.returnValue = false; log.push(ev.defaultPrevented) };
        el.addEventListener('p', passive, {passive: true});
        log.push(el.dispatchEvent(new Event('p', {cancelable: true})));

        const button = document.createElement('button');
        button.disabled = true;
        let clicks = 0;
        button.onclick = () => clicks++;
        button.click();
        button.dispatchEvent(new Event('click'));
        log.push(clicks);
        log.map(String).join()
    "#);
    assert_eq!(got, "InvalidStateError,0,null,false,bubbled,false,true,1");
}

#[test]
fn nested_dispatch_keeps_the_outer_path_after_reparenting() {
    let mut p = page("text/html", "<!doctype html><div id=host></div><div id=next></div>");
    let got = eval(&mut p, r#"
        const root = host.attachShadow({mode: 'closed'});
        const child = root.appendChild(document.createElement('span'));
        const log = [];
        const outer = new Event('outer', {composed:true, bubbles:true});
        root.addEventListener('outer', e => {
            next.append(child);
            child.dispatchEvent(new Event('inner', {bubbles:true}));
            log.push(e.composedPath()[0] === child, e.target === child);
        }, {capture:true});
        next.addEventListener('inner', e => log.push(e.target === child, e.composedPath()[1] === next));
        next.addEventListener('outer', () => log.push('wrong path'));
        host.addEventListener('outer', e => log.push(e.composedPath()[0] === host, e.target === host));
        child.dispatchEvent(outer);
        log.push(outer.composedPath().length);
        log.join()
    "#);
    assert_eq!(got, "true,true,true,true,true,true,0");
}

#[test]
fn user_agent_wheel_is_uncancelable_when_every_listener_is_passive() {
    let mut p = page("text/html", "<!doctype html><style>body{margin:0}#a,#b{height:100px}</style><div id=a></div><div id=b></div>");
    eval(&mut p, r#"
        window.log = [];
        const see = e => log.push(e.target.id + ':' + e.cancelable);
        a.addEventListener('wheel', see, {passive: true});
        b.addEventListener('wheel', see, {passive: true});
        b.addEventListener('wheel', () => {}, {passive: false});
    "#);
    for y in [50., 150.] {
        p.handle_command(PageCommand::Input(WebInputEvent::Wheel { x: 50., y, dx: 0., dy: 1. }), &mut FixedTextMeasurer);
    }
    assert_eq!(eval(&mut p, "log.join()"), "a:false,b:true");
    let script = "let c; a.addEventListener('wheel', e => c = e.cancelable, {once: true}); \
        a.dispatchEvent(new WheelEvent('wheel', {cancelable: true})); String(c)";
    assert_eq!(eval(&mut p, script), "true", "a script's own event keeps its flag");
}

#[test]
fn node_names_follow_namespace_owner_and_receiver_brand() {
    let mut p = page("text/html", "<!doctype html><body></body>");
    let got = eval(&mut p, r#"
        const html = 'http://www.w3.org/1999/xhtml';
        const el = document.createElementNS(html, 'p:MiXeD');
        const long = 'aé-' + 'b'.repeat(80);
        const log = [el.tagName, el.prefix, el.localName, document.createElementNS('urn:test', 'MiXeD').tagName,
            document.createElementNS(html, 'aéB').tagName, document.createElementNS(html, long).tagName === 'Aé-' + 'B'.repeat(80)];
        const xml = new Document();
        log.push(xml.adoptNode(el).tagName, el.nodeName, document.adoptNode(el).nodeName);
        for (const n of [document.createElement('form'), document.createElement('select'), document.createAttribute('a'),
            document.createDocumentFragment(), xml.createCDATASection('t'), xml.createProcessingInstruction('pi', 'v')]) {
            log.push(n.nodeType, n.nodeName);
        }
        for (const key of ['tagName', 'localName', 'prefix']) {
            const get = Object.getOwnPropertyDescriptor(Element.prototype, key).get;
            for (const other of [document, new Proxy(el, {})]) {
                try { get.call(other); log.push('accepted'); } catch (e) { log.push(e.name); }
            }
        }
        log.join(' ')
    "#);
    assert_eq!(got, "P:MIXED p MiXeD MiXeD AéB true p:MiXeD p:MiXeD P:MIXED \
        1 FORM 1 SELECT 2 a 11 #document-fragment 4 #cdata-section 7 pi \
        TypeError TypeError TypeError TypeError TypeError TypeError");
}

#[test]
fn namespace_lookups_and_attr_prefix() {
    let mut p = page("text/html", "<!doctype html><body></body>");
    let got = eval(&mut p, r#"
        const XMLNS = 'http://www.w3.org/2000/xmlns/', HTML = 'http://www.w3.org/1999/xhtml';
        const root = document.createElementNS('urn:root', 'r:root');
        root.setAttributeNS(XMLNS, 'xmlns:s', 'urn:s');
        root.setAttributeNS(XMLNS, 'xmlns', 'urn:default');
        const child = root.appendChild(document.createElementNS(null, 'child'));
        const text = child.appendChild(document.createTextNode('t'));
        const attr = document.createAttributeNS('urn:s', 's:a');
        const log = [];
        log.push(root.lookupPrefix('urn:root'), text.lookupPrefix('urn:s'), root.lookupPrefix(''), root.lookupPrefix(null));
        log.push(text.lookupNamespaceURI('s'), text.lookupNamespaceURI(''), root.lookupNamespaceURI('r'));
        log.push(child.lookupNamespaceURI('xml'), attr.lookupNamespaceURI('s'), attr.lookupPrefix('urn:s'));
        child.setAttributeNode(attr);
        log.push(attr.lookupPrefix('urn:s'), attr.prefix, attr.localName, attr.name, attr.namespaceURI);
        log.push(document.isDefaultNamespace(HTML), child.isDefaultNamespace('urn:default'), root.isDefaultNamespace(''));
        const fragment = document.createDocumentFragment();
        const doctype = document.implementation.createDocumentType('html', '', '');
        for (const node of [fragment, doctype]) log.push(node.lookupNamespaceURI('xml'), node.isDefaultNamespace(null));
        log.push(document.createAttribute('plain').prefix);
        log.map(String).join(' ')
    "#);
    assert_eq!(got, "r s null null \
        urn:s urn:default urn:root \
        http://www.w3.org/XML/1998/namespace null null \
        s s a s:a urn:s \
        true true false \
        null true null true \
        null");
}

#[test]
fn every_whatwg_encoding_has_its_name() {
    for (label, name) in [
        ("unicode20utf8", "UTF-8"), ("866", "IBM866"), ("latin2", "ISO-8859-2"), ("logical", "ISO-8859-8-I"),
        ("koi", "KOI8-R"), ("koi8-ru", "KOI8-U"), ("tis-620", "windows-874"), ("latin1", "windows-1252"),
        ("x-mac-ukrainian", "x-mac-cyrillic"), ("sjis", "Shift_JIS"), ("gb_2312-80", "GBK"),
        ("gb18030", "gb18030"), ("x-x-big5", "Big5"), ("x-euc-jp", "EUC-JP"), ("csiso2022jp", "ISO-2022-JP"),
        ("windows-949", "EUC-KR"), ("hz-gb-2312", "replacement"), ("unicodefffe", "UTF-16BE"),
        ("ucs-2", "UTF-16LE"), ("x-user-defined", "x-user-defined"),
    ] {
        let spaced = format!("\t\n\x0C\r {} ", label.to_ascii_uppercase());
        assert_eq!(from_label(&spaced).map(|c| c.name()), Some(name), "{label}");
    }
    for label in ["\x0Butf-8", "\u{A0}utf-8", "utf-7", ""] {
        assert_eq!(from_label(label), None, "{label:?}");
    }

    let user = from_label("x-user-defined").unwrap();
    assert_eq!(decode_with(b"a\x80\xFF", user), "a\u{F780}\u{F7FF}");
    let replacement = from_label("iso-2022-kr").unwrap();
    assert_eq!((decode_with(b"abc", replacement), decode_with(b"", replacement)), ("\u{FFFD}".into(), String::new()));
    let gbk = from_label("gbk").unwrap();
    assert_eq!(decode_with_fatal(b"ok", gbk, false), Ok("ok".into()));
    assert_eq!(decode_with_fatal(b"\xC4\xE3", gbk, false), Ok("\u{4F60}".into()));
    assert_eq!(decode_with_fatal(b"\x1B$B", from_label("iso-2022-jp").unwrap(), false), Ok(String::new()));
    assert_eq!(decode_with(b"\xC4\xE3\xFF", gbk), "\u{4F60}\u{FFFD}");
}

#[test]
fn document_character_set_reports_the_declared_encoding() {
    for (content_type, html, name) in [
        ("text/html; charset=gb2312", "<!doctype html>", "GBK"),
        ("text/html", "<!doctype html><meta charset=korean>", "EUC-KR"),
        ("text/html", "<!doctype html><meta charset=x-user-defined>", "windows-1252"),
    ] {
        let mut p = page(content_type, html);
        assert_eq!(eval(&mut p, "document.characterSet"), name, "{html}");
    }
}

#[test]
fn text_coder_bindings() {
    let mut p = page("text/html", "<!doctype html>");
    let got = eval(&mut p, r#"
        const log = [];
        for (const call of [() => TextDecoder(), () => TextEncoder(),
            () => Object.getOwnPropertyDescriptor(TextEncoder.prototype, 'encoding').get.call(TextEncoder.prototype)]) {
            try { call(); log.push('no error'); } catch (e) { log.push(e.name); }
        }
        // Reading the options detaches the input, which then holds nothing.
        const buffer = new Uint8Array([65]).buffer;
        log.push('[' + new TextDecoder().decode(buffer, { get stream() { buffer.transfer(); return false; } }) + ']');
        // A character split over chunks.
        const decoder = new TextDecoder('big5');
        log.push(decoder.decode(new Uint8Array([0xA4]), { stream: true }) + decoder.decode(new Uint8Array([0xA4])));
        log.join(' ')
    "#);
    assert_eq!(got, "TypeError TypeError TypeError [] \u{4E2D}");
}

#[test]
fn xml_namespace_scopes_and_reference_spelling() {
    let mut p = page("text/html", "<!doctype html><body></body>");
    let got = eval(&mut p, r#"
        const parse = s => new DOMParser().parseFromString(s, 'application/xml').documentElement;
        const svg = 'http://www.w3.org/2000/svg';
        const root = parse('<svg xmlns="' + svg + '" xmlns:q="urn:one"><q:x xmlns:q="urn:two">' +
            '<q:y/><g xmlns="urn:other"/><g/></q:x><q:z/><q:z xmlns:q="urn:three"/><q:z/></svg>');
        const a = root.firstChild, b = a.nextSibling;
        [root.namespaceURI, a.namespaceURI, a.firstChild.namespaceURI, a.firstChild.nextSibling.namespaceURI,
            a.lastChild.namespaceURI, b.namespaceURI, b.nextSibling.namespaceURI, root.lastChild.namespaceURI,
            a.cloneNode(true).firstChild.nodeName, root.cloneNode(false).namespaceURI].join('|')
    "#);
    assert_eq!(got, "http://www.w3.org/2000/svg|urn:two|urn:two|urn:other|http://www.w3.org/2000/svg|\
        urn:one|urn:three|urn:one|q:y|http://www.w3.org/2000/svg");
    let got = eval(&mut p, r#"
        const data = parse('<p t="A&amp;&#65;&#x41;">B&lt;&#x1F600;&unknown;&#1114112;</p>');
        [data.getAttribute('t'), data.textContent, parse('<p>&#X41;</p>').localName,
            parse('<p>&a&b;</p>').localName].join('|')
    "#);
    assert_eq!(got, "A&AA|B<😀&unknown;&#1114112;|parsererror|parsererror");
}
