//! DOM conformance: processing instruction pseudo-attributes, nested form
//! events and frame event timestamps.
#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

const URL: &str = "https://app.example/";

fn page(html: &str) -> PageSession {
    let mut mock = MockTransport::default();
    let mut response = RawHttpResponse::new(200, html.as_bytes().to_vec());
    response.headers = vec![("content-type".into(), "text/html".into())];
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
fn processing_instruction_constructor_uses_the_same_validation_and_node_document() {
    let mut p = page("<!doctype html><body></body>");
    let got = eval(&mut p, r#"
        class Marker extends ProcessingInstruction {}
        const pi = new Marker("mark", undefined);
        const log = [ProcessingInstruction.length, pi instanceof Marker, pi.ownerDocument === document, pi.target, pi.data];
        for (const create of [() => new ProcessingInstruction(), () => ProcessingInstruction("t"),
                () => new Marker("bad target"), () => new Marker("t", "?>")]) {
            try { create() } catch (e) { log.push(e.name) }
        }
        log.join('|')
    "#);
    assert_eq!(got, "1|true|true|mark||TypeError|TypeError|InvalidCharacterError|InvalidCharacterError");
}

#[test]
fn processing_instruction_attributes_follow_the_data() {
    let mut p = page("<!doctype html><body></body>");
    let got = eval(&mut p, r#"
        const log = [];
        const pi = document.createProcessingInstruction('t', `a = 'b&amp;&#x41;'  x="yy"`);
        log.push(pi.getAttributeNames(), pi.getAttribute('a'), pi.hasAttribute('X'));
        pi.removeAttribute('nothing');
        log.push(pi.data.length);
        pi.setAttribute('a', '<"');
        log.push(pi.data);
        pi.toggleAttribute('x');
        log.push(pi.cloneNode().getAttributeNames(), pi.data);
        pi.data = 'a="1" a="2"';
        log.push(pi.hasAttributes());
        for (const [name, value] of [['1a', ''], ['a', '\0'], ['\uD800', ''], ['a', '\uD800']])
            try { pi.setAttribute(name, value); log.push('set') } catch (e) { log.push(e.name) }
        log.map(String).join('|')
    "#);
    assert_eq!(got, "a,x|b&A|false|26|a=\"&lt;&quot;\" x=\"yy\"|a|a=\"&lt;&quot;\"|false|\
InvalidCharacterError|InvalidCharacterError|InvalidCharacterError|InvalidCharacterError");
}

#[test]
fn parser_preserves_quoted_delimiters_and_in_scope_attribute_prefixes() {
    let mut p = page("<!doctype html><body></body>");
    let got = eval(&mut p, r#"
        const div = document.createElement('div');
        div.innerHTML = '<?pi a=">"?>after';
        const xml = new DOMParser().parseFromString(
            '<r xmlns:p="urn:one"><a p:q="x" xmlns:p="urn:two"/><b p:q="y" q="z"/></r>', 'application/xml');
        const [a, b] = xml.documentElement.children;
        const attr = b.getAttributeNodeNS('urn:one', 'q');
        [div.firstChild.data, div.lastChild.data, a.getAttributeNS('urn:two','q'),
         attr.prefix, attr.name, attr.value, b.getAttributeNS(null, 'q'), b.getAttributeNames()].join('|')
    "#);
    assert_eq!(got, "a=\">\"|after|x|p|p:q|y|z|p:q,q");
}

#[test]
fn parsers_make_processing_instructions() {
    let mut p = page("<!doctype html><body></body>");
    let got = eval(&mut p, r#"
        const log = [];
        const div = document.createElement('div');
        div.innerHTML = '<?t  a="b" ?><?xml v?><?9?>';
        const pi = div.firstChild;
        log.push(pi.nodeType, pi.target, pi.data, pi.getAttribute('a'), div.childNodes[1].nodeType, div.childNodes[2].data);
        log.push(div.innerHTML);
        const xml = new DOMParser().parseFromString('<?t a="b"?>', 'application/xml');
        log.push(xml.firstChild.target, xml.firstChild.getAttribute('a'), xml.lastChild.localName);
        const html = new DOMParser().parseFromString('<p><?q z?></p>', 'text/html');
        log.push(html.querySelector('p').firstChild.target);
        const typed = new DOMParser().parseFromString(
            `<!DOCTYPE r PUBLIC "p" 's' [ <!ENTITY e "]>"> <!-- ] --> ]><r/>`, 'text/xml');
        log.push(typed.doctype.name, typed.doctype.publicId, typed.doctype.systemId, typed.documentElement.localName);
        log.map(String).join('|')
    "#);
    assert_eq!(got, "7|t|a=\"b\" |b|8|?9?|<?t a=\"b\" ?><!--?xml v?--><!--?9?-->|t|b|parsererror|q|r|p|s|r");
}

#[test]
fn nested_form_events_and_frame_timestamps() {
    let mut p = page("<!doctype html><body><iframe></iframe></body>");
    let got = eval(&mut p, r#"
        const log = [];
        const outer = document.body.appendChild(document.createElement('form'));
        const inner = outer.appendChild(document.createElement('div')).appendChild(document.createElement('form'));
        for (const [name, node] of [['inner', inner], ['outer', outer], ['body', document.body], ['window', window]]) {
            node.addEventListener('submit', () => log.push(name));
            node.addEventListener('submit', () => log.push(name + '-capture'), true);
        }
        inner.dispatchEvent(new Event('submit', {bubbles: true}));
        const w = frames[0];
        const before = w.performance.now(), stamp = new w.Event('x').timeStamp, after = w.performance.now();
        const event = new w.Event('x');
        const get = Object.getOwnPropertyDescriptor(Event.prototype, 'timeStamp').get;
        Object.setPrototypeOf(event, Event.prototype);
        log.push(stamp >= before && stamp <= after, get.call(event) >= stamp && event.timeStamp <= w.performance.now());
        log.map(String).join()
    "#);
    assert_eq!(got, "window-capture,body-capture,outer-capture,inner-capture,inner,true,true");
}
