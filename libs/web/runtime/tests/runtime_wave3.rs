use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const BASE: &str = "https://page.test/";

struct Tab {
    page: PageSession,
    wake: mpsc::Receiver<()>,
}
impl Tab {
    fn with(html: &str, network: MockTransport) -> Self {
        let (tx, wake) = mpsc::channel();
        let config = RuntimeConfig { wake: Some(Arc::new(move || { let _ = tx.send(()); })), ..Default::default() };
        let mut page = PageSession::with_transport(Size::new(800., 600.), config, network);
        page.handle_command(PageCommand::LoadHtml { base_url: BASE.into(), html: html.into() }, &mut FixedTextMeasurer);
        page.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
        Self { page, wake }
    }
    fn new(html: &str) -> Self {
        Self::with(html, MockTransport::default())
    }
    fn eval(&mut self, source: &str) -> String {
        let events = self.page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        for e in events {
            if let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = e {
                assert!(ok, "JS threw {value} on: {source}");
                return value;
            }
        }
        panic!("missing EvalResult for {source}");
    }
    fn wait_for(&mut self, expr: &str, want: &str) {
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            self.page.advance_time(Duration::from_millis(10), true, &mut FixedTextMeasurer);
            if self.eval(expr) == want { return; }
            assert!(Instant::now() < deadline, "timed out waiting for {expr} == {want} (got {})", self.eval(expr));
            let _ = self.wake.recv_timeout(Duration::from_millis(15));
        }
    }
}

#[test]
fn iframe_realms_srcdoc_document_write_and_post_message() {
    let mut t = Tab::new(
        "<!doctype html><body>\
         <iframe id='f1' name='kid' srcdoc=\"<!doctype html><script>window.v=42;parent.postMessage('hi-from-iframe','*');</script>\"></iframe>\
         <iframe id='f2'></iframe>\
         <script>window.msgs=[];window.addEventListener('message',e=>window.msgs.push(e.data));</script>\
         </body>",
    );
    t.wait_for("window.msgs.join(',')", "hi-from-iframe");
    assert_eq!(t.eval("window.length"), "2");
    assert_eq!(t.eval("window[0] === document.getElementById('f1').contentWindow"), "true");
    assert_eq!(t.eval("window.kid === window[0]"), "true");
    assert_eq!(t.eval("window[0].v"), "42");
    assert_eq!(t.eval("(() => { const d = document.getElementById('f2').contentDocument; d.open(); d.write('<p id=w>hello</p>'); d.close(); return d.getElementById('w').textContent; })()"), "hello");
}

#[test]
fn typed_module_imports_text_and_bytes_and_sri() {
    let mut net = MockTransport::default();
    net.insert(
        "GET",
        &Url::parse("https://page.test/hello.txt").unwrap(),
        RawHttpResponse { status: 200, status_text: None, headers: vec![("content-type".into(), "text/plain".into())], body: b"Hello typed!".to_vec() },
    );
    net.insert(
        "GET",
        &Url::parse("https://page.test/raw.bin").unwrap(),
        RawHttpResponse { status: 200, status_text: None, headers: vec![("content-type".into(), "application/octet-stream".into())], body: vec![1, 2, 3, 255] },
    );
    net.insert(
        "GET",
        &Url::parse("https://page.test/bad-sri.js").unwrap(),
        RawHttpResponse { status: 200, status_text: None, headers: vec![("content-type".into(), "text/javascript".into())], body: b"window.badRan = true;".to_vec() },
    );
    let mut t = Tab::with(
        "<!doctype html><body>\
         <script src='/bad-sri.js' integrity='sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA='></script>\
         <script type='module'>\
           import txt from '/hello.txt' with { type: 'text' };\
           import bin from '/raw.bin' with { type: 'bytes' };\
           window.out = txt + '|' + Array.from(bin).join(',');\
         </script></body>",
        net,
    );
    t.wait_for("typeof window.out", "string");
    assert_eq!(t.eval("window.out"), "Hello typed!|1,2,3,255");
    assert_eq!(t.eval("Boolean(window.badRan)"), "false");
}

#[test]
fn whatwg_charsets_shift_jis_iso8859_and_koi8r() {
    let mut t = Tab::new("<!doctype html><body></body>");
    assert_eq!(t.eval("new TextDecoder('shift_jis').decode(new Uint8Array([0x82, 0xA0]))"), "あ");
    assert_eq!(t.eval("new TextDecoder('iso-8859-2').decode(new Uint8Array([0xA1, 0xB1]))"), "Ąą");
    assert_eq!(t.eval("new TextDecoder('koi8-r').decode(new Uint8Array([0xE1, 0xC1]))"), "Аа");
    assert_eq!(t.eval("(() => { try { new TextDecoder('utf-8', {fatal:true}).decode(new Uint8Array([0xFF])); return 'no'; } catch(e) { return e.name; } })()"), "TypeError");
}

#[test]
fn live_collections_nodelist_movebefore_and_dom_apis() {
    let mut t = Tab::new("<!doctype html><body><div id='a'><span id='s'></span></div><div id='b'></div></body>");
    assert_eq!(t.eval("const cn = document.getElementById('a').childNodes; cn === document.getElementById('a').childNodes && cn.length === 1 && cn.keys === Array.prototype.keys"), "true");
    assert_eq!(t.eval("const ch = document.getElementById('a').children; ch === document.getElementById('a').children && ch.s === document.getElementById('s')"), "true");
    assert_eq!(t.eval("document.getElementById('s').webkitMatchesSelector('div > span#s')"), "true");
    assert_eq!(t.eval("HTMLScriptElement.supports('classic') && HTMLScriptElement.supports('module') && !HTMLScriptElement.supports('text/javascript')"), "true");
    assert_eq!(t.eval("const d = document.createElement('div'); d.append(document.createTextNode('ab'), document.createTextNode('cd')); d.firstChild.wholeText"), "abcd");
    assert_eq!(t.eval("const d2 = document.createElement('div'); d2.textContent = undefined; d2.textContent"), "");
    assert_eq!(t.eval("(() => { const log=[]; customElements.define('x-mv', class extends HTMLElement { connectedMoveCallback(){ log.push('moved'); } }); const el=document.createElement('x-mv'); document.getElementById('a').appendChild(el); document.getElementById('b').moveBefore(el, null); return log.join(',') + ':' + el.parentNode.id; })()"), "moved:b");
}

#[test]
fn readable_stream_byob_data_urls_headers_formdata_and_xhr_responsexml() {
    let mut t = Tab::new("<!doctype html><body></body>");
    // ReadableStream + Response.body BYOB with offset + disturbed checks
    t.eval(
        "window.streamRes = '';\
         (async () => {\
           const r = new Response('hello world');\
           const buf = new ArrayBuffer(14);\
           const reader = r.body.getReader({ mode: 'byob' });\
           const { value } = await reader.read(new Uint8Array(buf, 3));\
           const out = new TextDecoder().decode(new Uint8Array(value.buffer, 3, value.byteLength));\
           const dataResp = await fetch('data:text/plain;base64,SGVsbG8=');\
           const dataTxt = await dataResp.text();\
           window.streamRes = out + '|' + dataTxt + '|' + r.bodyUsed;\
         })();",
    );
    t.wait_for("window.streamRes", "hello world|Hello|true");
    // Headers live iteration + set-cookie uncombined + FormData File identity
    assert_eq!(t.eval("(() => { const h = new Headers(); h.append('set-cookie','a=1'); h.append('set-cookie','b=2'); return [...h].map(([k,v])=>k+':'+v).join(';'); })()"), "set-cookie:a=1;set-cookie:b=2");
    assert_eq!(t.eval("(() => { const fd = new FormData(); const b = new Blob(['x']); fd.set('f', b); return fd.get('f') === fd.getAll('f')[0] && fd.get('f') instanceof File; })()"), "true");
    // XHR responseXML + Document.rootElement + XML scripting disabled
    assert_eq!(t.eval("(() => { window.xran=0; const x=new XMLHttpRequest(); x.open('GET',\"data:text/xml,<svg xmlns='http://www.w3.org/2000/svg'><script>window.xran=1;</script></svg>\",false); x.send(); document.body.appendChild(x.responseXML.rootElement); return String(window.xran); })()"), "0");
}
