use makepad_web_net::{MockTransport, NetLimits, NetTransport, NetError, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{DisplayItem, FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const BASE: &str = "https://page.test/";
const WAIT: Duration = Duration::from_secs(4);
const SVG_NS: &str = "http://www.w3.org/2000/svg";

#[derive(Default)]
struct Site {
    mock: MockTransport,
}
impl Site {
    fn route(&mut self, path: &str, status: u16, headers: &[(&str, &str)], body: &[u8]) {
        let url = Url::parse_with_base(path, &Url::parse(BASE).unwrap()).unwrap();
        let mut response = RawHttpResponse::new(status, body);
        response.headers = headers.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
        self.mock.insert("GET", &url, response);
    }
    fn js(&mut self, path: &str, source: &str) {
        self.route(path, 200, &[("Content-Type", "text/javascript")], source.as_bytes());
    }
    fn tab(self, config: RuntimeConfig) -> Tab {
        let (wake, wakes) = mpsc::channel();
        let transport = Transport { mock: Arc::new(self.mock) };
        let config = RuntimeConfig { wake: Some(Arc::new(move || { let _ = wake.send(()); })), ..config };
        let page = PageSession::with_transport(Size::new(800., 600.), config, transport);
        Tab { page, wakes, console: Vec::new(), ops: Vec::new() }
    }
    fn page(self, html: &str) -> Tab {
        let mut tab = self.tab(Default::default());
        tab.load(html);
        tab
    }
}
struct Transport {
    mock: Arc<MockTransport>,
}
impl NetTransport for Transport {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.mock.round_trip(req, limits)
    }
}
struct Tab {
    page: PageSession,
    wakes: mpsc::Receiver<()>,
    console: Vec<(u8, String)>,
    ops: Vec<ResourceOp>,
}
impl Tab {
    fn collect(&mut self, events: Vec<RuntimeEvent>) -> Option<String> {
        let mut result = None;
        for event in events {
            match event {
                RuntimeEvent::Page(PageEvent::Console { level, message }) => self.console.push((level, message)),
                RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                    assert!(ok, "eval threw {value}, console {:?}", self.console);
                    result = Some(value);
                }
                RuntimeEvent::Resource(op) => self.ops.push(op),
                _ => {}
            }
        }
        result
    }
    fn command(&mut self, cmd: PageCommand) -> Option<String> {
        let events = self.page.handle_command(cmd, &mut FixedTextMeasurer);
        self.collect(events)
    }
    fn load(&mut self, html: &str) {
        self.console.clear();
        self.command(PageCommand::LoadHtml { base_url: BASE.into(), html: html.into() });
    }
    fn eval(&mut self, source: &str) -> String {
        self.command(PageCommand::EvalJs { id: 1, source: source.into() }).unwrap()
    }
    fn input(&mut self, event: WebInputEvent) {
        self.command(PageCommand::Input(event));
    }
    fn idle(&mut self) {
        let events = self.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
        self.collect(events);
    }
    fn until(&mut self, expression: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let events = self.page.poll(&mut FixedTextMeasurer);
            self.collect(events);
            if self.eval(expression) == "true" { return; }
            self.wakes.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("waiting for {expression}, console {:?}", self.console));
        }
    }
    fn errors(&self) -> u64 {
        self.page.stats().js_errors as u64
    }
    fn clean(&self) {
        assert_eq!(self.errors(), 0, "console {:?}", self.console);
        assert!(!self.console.iter().any(|(level, _)| *level >= 3), "console {:?}", self.console);
    }
    /// Every painted text run, in paint order, joined by `|`.
    fn texts(&mut self) -> String {
        self.idle();
        let list = self.page.display_list().unwrap();
        let runs: Vec<&str> = list.text_runs().map(|run| run.text.trim()).filter(|t| !t.is_empty()).collect();
        runs.join("|")
    }
    fn svgs(&mut self) -> usize {
        self.idle();
        self.page.display_list().unwrap().items.iter().filter(|i| matches!(i, DisplayItem::DrawSvg { .. })).count()
    }
    /// The width of the border box of the element `expression` names.
    fn width(&mut self, expression: &str) -> String {
        self.eval(&format!("({expression}).getBoundingClientRect().width"))
    }
    fn click(&mut self, expression: &str) {
        let at = self.eval(&format!("(()=>{{let r=({expression}).getBoundingClientRect();return [r.x+r.width/2,r.y+r.height/2].join()}})()"));
        let xy: Vec<f32> = at.split(',').map(|v| v.parse().unwrap()).collect();
        let (x, y) = (xy[0], xy[1]);
        self.input(WebInputEvent::MouseMove { x, y });
        self.input(WebInputEvent::MouseDown { x, y, button: 0, clicks: 1 });
        self.input(WebInputEvent::MouseUp { x, y, button: 0 });
    }
}

/// Text runs `wanted` appear in this order within `texts`.
fn in_order(texts: &str, wanted: &[&str]) {
    let mut from = 0;
    for w in wanted {
        let at = texts[from..].find(w).unwrap_or_else(|| panic!("{w:?} missing or out of order in {texts:?}"));
        from += at + w.len();
    }
}

fn sfnt() -> Vec<u8> {
    let mut sfnt = vec![0u8; 84];
    sfnt[..12].copy_from_slice(&[0, 1, 0, 0, 0, 1, 0, 16, 0, 0, 0, 0]);
    sfnt[12..16].copy_from_slice(b"head");
    sfnt[23] = 28;
    sfnt[27] = 54;
    sfnt[46..48].copy_from_slice(&1000u16.to_be_bytes());
    sfnt
}

#[test]
fn m6b_p1_caught_dynamic_import_zero_errors_and_no_temp_roots_leak() {
    let mut site = Site::default();
    site.route("/missing.js", 404, &[], b"");
    let mut t = site.tab(Default::default());
    t.page.set_stress_gc(true);
    t.load("<p>imports</p>");
    let run = "var done=0;(async()=>{for(let i=0;i<200;i++){try{await import('./missing.js?'+(i%4))}catch{} done++}})();0";
    t.eval(run);
    t.until("done===200");
    t.page.collect_garbage();
    let objects = t.page.js_heap_stats().unwrap().objects;
    t.eval(run);
    t.until("done===200");
    t.page.collect_garbage();
    let after = t.page.js_heap_stats().unwrap().objects;
    assert!(after <= objects + 16, "heap grew across caught imports: {objects} -> {after}");
    t.clean();
}

#[test]
fn posted_tasks_run_their_microtasks_before_rejection_notification() {
    let mut t = Site::default().page(r#"<script>
        var log = [], pending;
        onunhandledrejection = e => { log.push(e.reason); e.preventDefault() };
        onmessage = e => {
            if (e.data === 1) {
                pending = Promise.reject('caught');
                Promise.reject('reported');
                queueMicrotask(() => log.push('microtask'));
            } else {
                log.push('second');
                pending.catch(() => {});
            }
        };
        postMessage(1, '*');
        postMessage(2, '*');
    </script>"#);
    t.until("log.includes('reported')");
    assert_eq!(t.eval("log.join()"), "microtask,second,reported");
    t.clean();
}

#[test]
fn rejection_handlers_can_suppress_pending_reports_in_the_same_batch() {
    let mut t = Site::default().page(r#"<script>
        var log = [];
        onunhandledrejection = e => {
            e.preventDefault();
            log.push(e.reason);
            e.promise.catch(() => {});
            later.catch(() => {});
        };
        onrejectionhandled = e => log.push('handled');
        Promise.reject('first');
        var later = Promise.reject('next');
    </script>"#);
    t.until("log.length > 0");
    assert_eq!(t.eval("log.join()"), "first");
    t.clean();
}

#[test]
fn promise_unhandledrejection_cancelable_and_rejectionhandled() {
    let mut site = Site::default();
    site.route("/bad.js", 404, &[], b"");
    let mut t = site.page(r#"<script>var seen=[], handled=[], kinds=[];
        addEventListener('unhandledrejection', e => {
            kinds.push(e instanceof PromiseRejectionEvent && e.cancelable && e.promise instanceof Promise);
            seen.push(typeof e.reason === 'string' ? e.reason : e.reason.name);
            if (e.reason === 'quiet') e.preventDefault();
        });
        addEventListener('rejectionhandled', e => handled.push(e.reason));</script>"#);
    t.eval("var p1=Promise.reject('quiet');0");
    t.until("seen.length===1");
    assert_eq!(t.errors(), 0, "a canceled unhandledrejection is no error");
    t.eval("var p2=Promise.reject('loud');0");
    t.until("seen.length===2");
    assert_eq!(t.errors(), 1);
    t.eval("import('./bad.js');0");
    t.until("seen.length===3");
    assert_eq!(t.errors(), 2);
    t.eval("Promise.reject('caught').catch(()=>{});0");
    t.eval("p2.catch(()=>{});0");
    t.until("handled.length===1");
    assert_eq!(t.eval("[seen.join(), handled.join(), kinds.every(k=>k)].join('|')"), "quiet,loud,TypeError|loud|true");
    assert_eq!(t.eval("new PromiseRejectionEvent('x',{promise:p1,reason:5}).reason"), "5");
    assert_eq!(t.eval("try{new PromiseRejectionEvent('x',{})}catch(e){e.name}"), "TypeError");
    assert_eq!(t.errors(), 2);
}

#[test]
fn m6b_p2_document_write_importmap_sync_and_font_order_batch() {
    let mut site = Site::default();
    site.js("/mapped.js", "export const v = 'mapped';");
    for path in ["/fa", "/fb"] { site.route(path, 200, &[], &sfnt()); }
    let mut t = site.page(r#"<script>var got;
        document.write('<script type="importmap">{"imports":{"mapped":"/mapped.js"}}<\/script>');
        import('mapped').then(m => got = m.v, e => got = 'error ' + e.message);</script>
        <style id="faces">@font-face{font-family:FA;src:url(/fa)} @font-face{font-family:FB;src:url(/fb)}</style>"#);
    t.until("got!==undefined");
    assert_eq!(t.eval("got"), "mapped");
    t.eval("var ok;Promise.all([document.fonts.load('16px FA'),document.fonts.load('16px FB')]).then(()=>ok=true);0");
    t.until("ok===true && document.fonts.check('16px FA') && document.fonts.check('16px FB')");
    t.ops.clear();
    t.eval("document.getElementById('faces').remove();document.fonts.size");
    t.idle();
    let order: Vec<&str> = t.ops.iter().filter_map(|op| match op {
        ResourceOp::RemoveFont { .. } => Some("remove"),
        ResourceOp::SetFontOrder { .. } => Some("order"),
        _ => None,
    }).collect();
    assert_eq!(order, ["remove", "remove", "order"], "removals batch before one order update");
    t.clean();
}

#[test]
fn modern_dom_clone_node_create_element_ns_and_constants() {
    let mut t = Site::default().page(r#"<template id="tpl"><div class="row"><span>one</span><b>two</b></div></template>
        <div id="host"></div><p id="a">x</p><p id="b">y</p>"#);
    let g = "var $=id=>document.getElementById(id);";
    assert_eq!(t.eval(&format!("{g}[Node.ELEMENT_NODE,Node.TEXT_NODE,Node.DOCUMENT_FRAGMENT_NODE,Node.DOCUMENT_POSITION_FOLLOWING,Node.DOCUMENT_POSITION_CONTAINED_BY,document.body.ELEMENT_NODE].join()")), "1,3,11,4,16,1");
    assert_eq!(t.eval("var c=$('tpl').content.cloneNode(true);$('host').appendChild(c);[$('host').querySelector('.row b').textContent,$('tpl').content.childNodes.length,c.childNodes.length].join()"), "two,1,0");
    assert_eq!(t.eval("[$('a').cloneNode().childNodes.length,$('a').cloneNode(true).textContent,$('a').cloneNode().id].join()"), "0,x,a");
    assert_eq!(t.eval("[$('a').compareDocumentPosition($('b')),$('b').compareDocumentPosition($('a')),document.body.compareDocumentPosition($('a')),$('a').compareDocumentPosition($('a'))].join()"), "4,2,20,0");
    assert_eq!(t.eval("[$('a').isEqualNode($('a').cloneNode(true)),$('a').isEqualNode($('b')),$('a').isSameNode($('a')),$('a').isSameNode($('a').cloneNode())].join()"), "true,false,true,false");
    assert_eq!(t.eval("var d=document.createElement('div');for(const s of ['a','','b'])d.appendChild(document.createTextNode(s));d.normalize();[d.childNodes.length,d.textContent].join()"), "1,ab");
    assert_eq!(t.eval("[document.getElementsByTagName('p').length,document.getElementsByClassName('row').length,$('host').getElementsByTagName('span').length].join()"), "2,1,1");
    assert_eq!(t.eval("var doc=new DOMParser().parseFromString('<i id=imp>i</i>','text/html');var imp=document.importNode(doc.body.firstChild,true);[imp.ownerDocument===document,doc.body.childNodes.length,doc.body.firstChild.ownerDocument===doc].join()"), "true,1,true");
    assert_eq!(t.eval("var ad=document.adoptNode(doc.body.firstChild);[ad.ownerDocument===document,doc.body.childNodes.length,ad.parentNode].join()"), "true,0,");
    let svg = format!("var s=document.createElementNS('{SVG_NS}','svg');s.setAttribute('viewBox','0 0 10 10');s.setAttribute('width','40');s.setAttribute('height','40');\
        var r=document.createElementNS('{SVG_NS}','rect');r.setAttribute('width','10');r.setAttribute('height','10');s.appendChild(r);document.body.appendChild(s);\
        [s.namespaceURI,s.tagName,s.getAttribute('viewBox'),document.createElementNS(null,'Mixed').tagName,document.createElementNS('http://www.w3.org/1999/xhtml','DIV').tagName].join()");
    assert_eq!(t.eval(&svg), format!("{SVG_NS},svg,0 0 10 10,Mixed,DIV"));
    assert_eq!(t.svgs(), 1, "the created SVG renders inline");
    t.clean();
}

#[test]
fn modern_dom_parent_child_conveniences_and_insert_adjacent() {
    let mut t = Site::default().page(r#"<ul id="list"><li id="m">m</li></ul><div id="wrap"><span id="t">T</span></div>
        <script>var $=id=>document.getElementById(id);function li(s){var e=document.createElement('li');e.textContent=s;return e}</script>"#);
    assert_eq!(t.eval("$('list').append(li('x'),'s');$('list').prepend('p');$('list').textContent"), "pmxs");
    assert_eq!(t.eval("$('m').before(li('b'));$('m').after('A',li('B'));$('list').textContent"), "pbmABxs");
    assert_eq!(t.eval("var keep=$('m').previousSibling;$('m').replaceWith(li('R'),'r',keep);[$('list').textContent,$('m')].join()"), "pRrbABxs,");
    assert_eq!(t.eval("var o=li('o');keep.replaceWith(keep,o);var o2=li('q');keep.before(o2,keep);[$('list').textContent,keep.nextSibling===o,keep.previousSibling===o2].join()"),
        "pRrqboABxs,true,true", "replaceWith/before with this among several nodes keep their place");
    assert_eq!(t.eval("var f=document.createDocumentFragment();f.append('1',li('2'));$('list').replaceChildren(f,'3');[$('list').childNodes.length,$('list').textContent,f.childNodes.length].join()"), "3,123,0");
    assert_eq!(t.eval("var t=$('t');t.insertAdjacentHTML('beforebegin','<i>1</i>');t.insertAdjacentText('afterbegin','2');\
        var e=document.createElement('b');e.textContent='3';var back=t.insertAdjacentElement('beforeend',e);t.insertAdjacentHTML('afterend','<u>4</u>');\
        [$('wrap').textContent,back===e,$('wrap').children.length].join()"), "12T34,true,3");
    assert_eq!(t.eval("try{$('t').insertAdjacentHTML('middle','x')}catch(e){e.name}"), "SyntaxError");
    assert_eq!(t.eval("[document.createElement('p').insertAdjacentElement('afterend',li('z')),$('t').toggleAttribute('hidden'),$('t').hasAttribute('hidden'),\
        $('t').toggleAttribute('hidden'),$('t').toggleAttribute('data-x',true),$('t').toggleAttribute('data-x',true),$('t').toggleAttribute('data-y',false)].join()"), ",true,true,false,true,true,false");
    assert_eq!(t.eval("var at=$('t').attributes;[$('t').getAttributeNames().join(' '),$('t').hasAttributes(),document.createElement('p').hasAttributes(),at.length,at[1].name+'='+at[1].value].join()"), "id data-x,true,false,2,data-x=");
    assert_eq!(t.eval("String($('t').scrollIntoView())"), "[object Promise]", "scroll methods answer a promise");
    assert_eq!(t.texts(), "1|•|2|3|1|2|T|3|4");
    t.clean();
}

#[test]
fn dom_parser_html_svg_xml_and_xml_serializer() {
    let mut t = Site::default().page("<p>host page</p>");
    assert_eq!(t.eval("var d=new DOMParser().parseFromString('<p class=x>Hi <b>there</b></p><script>window.ran=1<\\/script>','text/html');\
        [d.body.firstChild.tagName,d.querySelector('b').textContent,d instanceof Document,d.documentElement.tagName,document.querySelector('b'),window.ran].join()"), "P,there,true,HTML,,");
    let svg = format!("var s=new DOMParser().parseFromString('<svg xmlns=\"{SVG_NS}\" viewBox=\"0 0 4 4\"><linearGradient id=\"g\"><stop offset=\"0\"/></linearGradient></svg>','image/svg+xml');\
        [s.documentElement.tagName,s.documentElement.namespaceURI,s.documentElement.getAttribute('viewBox'),s.documentElement.firstChild.tagName,s.getElementById('g')===s.documentElement.firstChild].join()");
    assert_eq!(t.eval(&svg), format!("svg,{SVG_NS},0 0 4 4,linearGradient,true"));
    assert_eq!(t.eval("var x=new DOMParser().parseFromString('<?xml version=\"1.0\"?><root><item n=\"1\">a &amp; b</item><!-- note --><![CDATA[<raw>]]></root>','application/xml');\
        [x.documentElement.tagName,x.querySelector('item').textContent,x.querySelector('item').getAttribute('n'),x.documentElement.lastChild.textContent,x.documentElement.childNodes.length].join('|')"), "root|a & b|1|<raw>|3");
    assert_eq!(t.eval("['<a><b></a>','<a/><b/>','text','<a x=1/>'].map(s=>new DOMParser().parseFromString(s,'text/xml').getElementsByTagName('parsererror').length).join()"), "1,1,1,1");
    assert_eq!(t.eval("['<a\\u00a0x=\"1\"/>','<a x=\"1\"\\u00a0/>','<a\\u3000/>'].map(s=>new DOMParser().parseFromString(s,'application/xml').getElementsByTagName('parsererror').length).join()"),
        "1,1,1", "non-ASCII whitespace in a tag is malformed XML, never a char-boundary panic");
    assert_eq!(t.eval("try{new DOMParser().parseFromString('x','text/plain')}catch(e){e.name}"), "TypeError");
    assert_eq!(t.eval("var ser=new XMLSerializer();[ser.serializeToString(d.body.firstChild),ser.serializeToString(x.documentElement.firstChild)].join('|')"),
        "<p class=\"x\">Hi <b>there</b></p>|<item n=\"1\">a &amp; b</item>");
    assert_eq!(t.eval("try{DOMParser()}catch(e){e.name}"), "TypeError");
    t.eval("d=s=x=null;0");
    t.page.collect_garbage();
    let nodes = t.page.dom().node_count();
    t.eval("for(let i=0;i<50;i++)new DOMParser().parseFromString('<div><p>'+i+'</p></div>',i%2?'text/html':'application/xml');0");
    t.page.collect_garbage();
    assert_eq!(t.page.dom().node_count(), nodes, "parsed documents nobody holds are reclaimed");
    t.clean();
}

#[test]
fn dynamic_css_style_declaration_proxy_all_properties() {
    let mut t = Site::default().page(r#"<div id="box">box</div>"#);
    t.eval("var b=document.getElementById('box'),s=b.style;s.borderRadius='6px';s.gap='4px';s.gridTemplateColumns='1fr 2fr';s.justifyContent='center';\
        s.alignItems='center';s.zIndex='3';s.boxShadow='0 0 2px red';s.fontFamily='serif';s.cssFloat='left';0");
    assert_eq!(t.eval("[s.borderRadius,s.gap,s.gridTemplateColumns,s.justifyContent,s.alignItems,s.zIndex,s.fontFamily,s.cssFloat].join('|')"),
        "6px|4px|1fr 2fr|center|center|3|serif|left");
    assert!(t.eval("s.boxShadow").contains("2px"));
    assert_eq!(t.eval("[s===b.style,s instanceof CSSStyleDeclaration,s.notAProperty,'gap' in s,'notAProperty' in s,s.length>=9,s[0],s[0]===s.item(0),\
        Array.from({length:s.length},(_,i)=>s[i]===s.item(i)).every(x=>x),typeof s[s.length],typeof s[99],s.item(99)].join('|')"),
        "true|true||true|false|true|border-top-left-radius|true|true|undefined|undefined|", "style[i] is item(i), undefined past the end");
    assert_eq!(t.eval("s.setProperty('width','120px');[s.getPropertyValue('width'),s.width,b.getAttribute('style').includes('width: 120px')].join()"), "120px,120px,true");
    assert_eq!(t.eval("s.expando='kept';[s.expando,b.getAttribute('style').includes('expando')].join()"), "kept,false");
    assert_eq!(t.width("b"), "120");
    t.eval("s.width='150px';0");
    assert_eq!(t.width("b"), "150", "a style write relayouts");
    t.eval("s.width='';s.cssFloat='';0");
    assert_eq!(t.width("b"), "784", "back to the body's content width");
    assert_eq!(t.eval("s.cssText='height: 30px; color: red';[s.height,s.borderRadius,s.length,b.getBoundingClientRect().height].join()"), "30px,,2,30");
    assert_eq!(t.eval("var c=getComputedStyle(b);[c.length>300,c.item(0),c[0]===c.item(0),typeof c.color].join()"), "true,accent-color,true,string",
        "a computed declaration lists every longhand");
    t.clean();
}

#[test]
fn shadow_dom_open_closed_and_declarative_shadow_dom() {
    let mut t = Site::default().page(r#"<div id="o">light-o</div><div id="c"></div>
        <div id="d"><template shadowrootmode="open"><p id="inner">decl</p></template></div>
        <div id="dc"><template shadowrootmode="closed"><p>closed-decl</p></template></div>
        <p id="inner">light</p><script>var $=id=>document.getElementById(id);</script>"#);
    assert_eq!(t.eval("var so=$('o').attachShadow({mode:'open'});so.innerHTML='<span id=\"x\">open</span>';\
        [$('o').shadowRoot===so,so.mode,so.host===$('o'),so instanceof ShadowRoot,so instanceof DocumentFragment,so.delegatesFocus].join()"), "true,open,true,true,true,false");
    assert_eq!(t.eval("var sc=$('c').attachShadow({mode:'closed'});sc.innerHTML='<span id=\"y\">closed</span>';[$('c').shadowRoot,sc.mode].join()"), ",closed");
    assert_eq!(t.eval("[()=>$('o').attachShadow({mode:'open'}),()=>document.createElement('img').attachShadow({mode:'open'}),()=>$('c').attachShadow({})]\
        .map(f=>{try{f();return 'ok'}catch(e){return e.name}}).join()"), "NotSupportedError,NotSupportedError,TypeError");
    assert_eq!(t.eval("[$('d').shadowRoot.getElementById('inner').textContent,$('inner').textContent,$('dc').shadowRoot,$('d').querySelector('template')].join()"), "decl,light,,");
    assert_eq!(t.eval("var x=so.getElementById('x');[x.isConnected,x.getRootNode()===so,x.getRootNode({composed:true})===document,$('x'),document.querySelector('#x')].join()"), "true,true,true,,");
    assert_eq!(t.eval("[so.innerHTML,document.body.innerHTML.includes('open')].join()"), "<span id=\"x\">open</span>,false");
    let texts = t.texts();
    in_order(&texts, &["open", "closed", "decl", "closed-decl", "light"]);
    assert!(!texts.contains("light-o"), "a host without slots hides its light children: {texts}");
    t.clean();
}

#[test]
fn shadow_dom_slots_fallback_flattening_and_slotchange() {
    let mut t = Site::default().page(r#"<div id="h"><span slot="title">T1</span><span id="b1">body1</span><span id="b2">body2</span></div>
        <script>var h=document.getElementById('h'),sr=h.attachShadow({mode:'open'}),changes=[];
        sr.innerHTML='<slot name="title"><i>no title</i></slot><b>#</b><slot id="main"></slot><b>#</b><slot name="foot"><i>fallback</i></slot>';
        sr.addEventListener('slotchange',e=>changes.push(e.target.name||'default'));
        var slot=n=>sr.querySelector(n?'slot[name='+n+']':'#main');</script>"#);
    in_order(&t.texts(), &["T1", "#", "body1", "body2", "#", "fallback"]);
    assert_eq!(t.eval("[slot('title').assignedNodes().length,slot('').assignedNodes().length,slot('foot').assignedNodes().length,slot('foot').assignedNodes({flatten:true})[0].tagName,\
        document.getElementById('b1').assignedSlot===slot(''),slot('') instanceof HTMLSlotElement,slot('foot').name].join()"), "1,2,0,I,true,true,foot");
    t.until("changes.length>=2");
    t.eval("changes=[];document.getElementById('b2').slot='foot';0");
    t.until("changes.length===2");
    assert_eq!(t.eval("[changes.sort().join(),document.getElementById('b2').getAttribute('slot'),slot('foot').assignedNodes()[0].id].join('|')"), "default,foot|foot|b2");
    let texts = t.texts();
    in_order(&texts, &["T1", "#", "body1", "#", "body2"]);
    assert!(!texts.contains("fallback"), "an assigned slot hides its fallback: {texts}");
    t.clean();
}

#[test]
fn shadow_dom_scoped_styles_host_slotted_and_adopted_stylesheets() {
    let mut t = Site::default().page(r#"<style>span{color:rgb(255,0,0)} #h{--theme:rgb(0,0,255);color:rgb(0,128,0);padding-top:5px;margin-top:1px !important}
        .item{color:rgb(255,0,0)} .card{width:10px}</style>
        <div id="h" class="dark"><b class="item">slotted</b></div><div id="h2"></div><div id="h3"></div><div class="card" id="lc">light card</div>
        <script>var sr=document.getElementById('h').attachShadow({mode:'open'});
        sr.innerHTML='<style>:host{display:block;padding-top:3px;margin-top:7px !important} :host(.dark){border:2px solid rgb(1,1,1)} :host(.light){border:9px solid rgb(9,9,9)}'
          +' ::slotted(.item){color:rgb(1,2,3) !important} em{color:var(--theme)}</style><span id="s1">inner</span><em id="v">var</em><slot></slot>';
        var sheet=new CSSStyleSheet();sheet.replaceSync('.card{width:77px;display:block}');
        var r2=document.getElementById('h2').attachShadow({mode:'open'}),r3=document.getElementById('h3').attachShadow({mode:'closed'});
        r2.innerHTML=r3.innerHTML='<div class="card">card</div>';r2.adoptedStyleSheets=[sheet];r3.adoptedStyleSheets=[sheet];
        var cs=e=>getComputedStyle(e);</script>"#);
    assert_eq!(t.eval("[cs(sr.getElementById('s1')).color,cs(sr.getElementById('v')).color,cs(document.querySelector('.item')).color].join('|')"),
        "rgb(0, 128, 0)|rgb(0, 0, 255)|rgb(1, 2, 3)");
    assert_eq!(t.eval("var hs=cs(document.getElementById('h'));[hs.display,hs.paddingTop,hs.marginTop,hs.borderTopColor].join()"), "block,5px,7px,rgb(1, 1, 1)");
    assert_eq!(t.eval("[r2.querySelector('.card').getBoundingClientRect().width,r3.querySelector('.card').getBoundingClientRect().width,document.getElementById('lc').getBoundingClientRect().width,sheet.cssRules.length].join()"), "77,77,10,1");
    t.eval("sheet.replaceSync('.card{width:55px;display:block}');sheet.insertRule('.card{height:9px}',1);0");
    assert_eq!(t.eval("[r2.querySelector('.card').getBoundingClientRect().width,r3.querySelector('.card').getBoundingClientRect().height,sheet.cssRules.length].join()"), "55,9,2");
    t.eval("var p;sheet.replace('.card{width:33px}').then(x=>p=x===sheet);0");
    t.until("p===true");
    assert_eq!(t.eval("[sheet.cssRules.length,r2.adoptedStyleSheets.length,r2.adoptedStyleSheets[0]===sheet].join()"), "1,1,true");
    assert_eq!(t.width("r2.querySelector('.card')"), "33");
    assert_eq!(t.eval("try{sr.adoptedStyleSheets=[{}]}catch(e){e.name}"), "TypeError");
    assert_eq!(t.eval("var own=document.querySelector('style').sheet,ne=[];\
        for(const f of [()=>sr.adoptedStyleSheets=[own],()=>own.replaceSync('p{}')])try{f()}catch(e){ne.push(e.name)}\
        own.replace('p{}').catch(e=>ne.push('async:'+e.name));[ne.join(),sr.adoptedStyleSheets.length].join('|')"), "NotAllowedError,NotAllowedError|0");
    t.until("ne.length===3");
    assert_eq!(t.eval("ne[2]"), "async:NotAllowedError", "replace on a <style> sheet rejects");
    assert_eq!(t.eval("var im=new CSSStyleSheet();im.replaceSync('@import url(x.css); .a{color:red}');[im.cssRules.length,im.cssRules[0].cssText].join('|')"),
        "1|.a { color: red; }", "a constructed sheet drops @import from cssRules too");
    assert_eq!(t.eval("var held=own.cssRules,n=held.length;own.insertRule('.z{}',n);var grown=[held===own.cssRules,held.length===n+1,held[n].cssText];\
        own.deleteRule(n);grown.concat(held.length===n,held[n]).join('|')"), "true|true|.z { }|true|", "a held cssRules follows insertRule and deleteRule");
    assert_eq!(t.eval("var h4=document.body.appendChild(document.createElement('div')),r4=h4.attachShadow({mode:'open'});\
        r4.innerHTML='<style>i{color:rgb(0,0,9)}</style><div style=\"display:none\"><span id=\"hs\">s</span><i id=\"hi\">i</i></div>';\
        [cs(r4.getElementById('hs')).color,cs(r4.getElementById('hi')).color].join('|')"),
        "rgb(0, 0, 0)|rgb(0, 0, 9)", "an unrendered shadow element matches its own tree's rules, not the document's");
    assert_eq!(t.eval("document.adoptedStyleSheets=[sheet];document.getElementById('lc').getBoundingClientRect().width"), "33");
    t.eval("document.getElementById('h').className='light';0");
    assert_eq!(t.eval("cs(document.getElementById('h')).borderTopColor"), "rgb(9, 9, 9)");
    t.clean();
}

#[test]
fn shadow_dom_composed_events_retargeting_and_closed_path() {
    let mut t = Site::default().page(r#"<div id="host"></div><div id="closedHost"></div>
        <script>var host=document.getElementById('host'),sr=host.attachShadow({mode:'open'});sr.innerHTML='<button id="btn">b</button>';
        var btn=sr.getElementById('btn'),log=[];
        document.addEventListener('ping',e=>log.push('doc:'+e.target.id+':'+e.composedPath().length));
        host.addEventListener('ping',e=>log.push('host:'+e.target.id));
        sr.addEventListener('ping',e=>log.push('sr:'+e.target.id));
        btn.addEventListener('ping',e=>log.push('btn:'+e.target.id+':'+e.composedPath()[0].id));
        var ch=document.getElementById('closedHost'),cr=ch.attachShadow({mode:'closed'});cr.innerHTML='<i id="ci">c</i>';var paths=[];
        document.addEventListener('pong',e=>paths.push(e.composedPath().map(n=>n.id||n.nodeName||'window').join('>')));
        cr.firstChild.addEventListener('pong',e=>paths.push(e.composedPath().length));</script>"#);
    assert_eq!(t.eval("btn.dispatchEvent(new CustomEvent('ping',{bubbles:true,composed:true}));log.join()"), "btn:btn:btn,sr:btn,host:host,doc:host:7");
    assert_eq!(t.eval("log=[];var ev=new CustomEvent('ping',{bubbles:true});btn.dispatchEvent(ev);[log.join(),ev.composed,ev.composedPath().length].join('|')"), "btn:btn:btn,sr:btn|false|0");
    assert_eq!(t.eval("var pe=new Event('pong',{bubbles:true,composed:true});cr.firstChild.dispatchEvent(pe);[paths.join('|'),pe.target].join('|')"),
        "7|closedHost>BODY>HTML>#document>window|");
    assert_eq!(t.eval("log=[];host.addEventListener('click',e=>log.push('click:'+e.target.id+':'+e.composed));btn.dispatchEvent(new MouseEvent('click',{bubbles:true,composed:true}));log.join()"), "click:host:true");
    t.clean();
}

#[test]
fn custom_elements_define_subclass_constructor_and_full_lifecycle() {
    let mut t = Site::default().page(r#"<style>my-box{display:block;width:20px} my-box:defined{width:40px}</style><my-box id="pre"></my-box>
        <script>var log=[],defined='no';
        class MyBox extends HTMLElement {
            static get observedAttributes() { return ['label']; }
            constructor() { super(); log.push('ctor'); }
            connectedCallback() { log.push('conn:' + this.isConnected); }
            disconnectedCallback() { log.push('disc'); }
            attributeChangedCallback(n, o, v) { log.push('attr:' + n + ':' + o + ':' + v); }
        }
        customElements.whenDefined('my-box').then(c => defined = c === MyBox ? 'yes' : 'wrong');</script>"#);
    assert_eq!(t.width("document.getElementById('pre')"), "20");
    assert_eq!(t.eval("var pre=document.getElementById('pre');customElements.define('my-box',MyBox);[log.join(),pre instanceof MyBox,customElements.get('my-box')===MyBox,customElements.getName(MyBox)].join('|')"),
        "ctor,conn:true|true|true|my-box");
    t.until("defined==='yes'");
    assert_eq!(t.width("pre"), "40", ":defined matches once upgraded");
    assert_eq!(t.eval("log=[];var b=new MyBox();[b instanceof MyBox,b instanceof HTMLElement,b.tagName,b.isConnected,log.join()].join()"), "true,true,MY-BOX,false,ctor");
    assert_eq!(t.eval("log=[];var c=document.createElement('my-box');c.setAttribute('label','x');document.body.appendChild(c);c.setAttribute('label','y');c.setAttribute('other','z');c.removeAttribute('label');c.remove();log.join()"),
        "ctor,attr:label:null:x,conn:true,attr:label:x:y,attr:label:y:null,disc");
    assert_eq!(t.eval("['my-box','nodash','Upper-case','font-face','1-a','-a','a-\u{1F600}','math-\u{3b1}'].map(n=>{try{customElements.define(n,class extends HTMLElement{});return 'ok'}catch(e){return e.name}}).join()"),
        "NotSupportedError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,ok,ok");
    assert_eq!(t.eval("[()=>customElements.define('x-y',42),()=>customElements.define('x-z',MyBox),()=>new (class extends HTMLElement{})(),()=>HTMLElement()]\
        .map(f=>{try{f();return 'ok'}catch(e){return e.name}}).join()"), "TypeError,NotSupportedError,TypeError,TypeError");
    assert_eq!(t.eval("var w;customElements.whenDefined('not valid').catch(e=>w=e.name);0"), "0");
    t.until("w==='SyntaxError'");
    assert_eq!(t.eval("var u=document.createElement('late-el');document.body.appendChild(u);class Late extends HTMLElement{};customElements.define('late-el',Late);u instanceof Late"), "true");
    t.clean();
}

#[test]
fn custom_elements_html_parser_upgrade_and_declarative_shadow() {
    let mut t = Site::default().page(r#"<my-card id="c1" label="Hi"><template shadowrootmode="open"><p>shadow <slot></slot></p></template>light1</my-card>
        <my-card id="c2" label="Yo"></my-card><script>var before=[document.getElementById('c1'),document.getElementById('c2')],log=[];</script>"#);
    t.eval("customElements.define('my-card',class MyCard extends HTMLElement{\
        static get observedAttributes(){return['label']}\
        constructor(){super();log.push('ctor:'+this.id+':'+(this.shadowRoot!==null));if(!this.shadowRoot)this.attachShadow({mode:'open'}).innerHTML='<b>made</b>'}\
        connectedCallback(){log.push('conn:'+this.id)}\
        attributeChangedCallback(n,o,v){log.push('attr:'+this.id+':'+o+':'+v)}});0");
    assert_eq!(t.eval("log.join()"), "ctor:c1:true,attr:c1:null:Hi,conn:c1,ctor:c2:false,attr:c2:null:Yo,conn:c2");
    assert_eq!(t.eval("var C=customElements.get('my-card');[document.getElementById('c1')===before[0],before.every(e=>e instanceof C),before[1].shadowRoot.innerHTML].join()"), "true,true,<b>made</b>");
    in_order(&t.texts(), &["shadow", "light1", "made"]);
    // A parser-inserted element of a defined name is constructed directly, in document order.
    t.eval("log=[];document.body.insertAdjacentHTML('beforeend','<my-card id=\"c3\" label=\"Z\"></my-card>');0");
    assert_eq!(t.eval("log.join()"), "ctor:c3:false,attr:c3:null:Z,conn:c3");
    t.clean();
}

#[test]
fn shadow_dom_interactive_click_and_focus_hit_test() {
    let mut t = Site::default().page(r#"<div id="outer"></div>
        <script>var outer=document.getElementById('outer'),or=outer.attachShadow({mode:'open'});or.innerHTML='<p>head</p><div id="inner"></div>';
        var inner=or.getElementById('inner'),ir=inner.attachShadow({mode:'open'});
        ir.innerHTML='<button id="go" style="display:block;box-sizing:border-box;width:100px;height:40px">Go</button>';var go=ir.getElementById('go'),clicks=[];
        outer.addEventListener('click',e=>clicks.push('outer:'+e.target.id+':'+e.composedPath()[0].id));
        go.addEventListener('click',e=>clicks.push('go:'+e.target.id));
        document.addEventListener('click',e=>clicks.push('doc:'+e.target.id+':'+e.composed));</script>"#);
    assert_eq!(t.width("go"), "100");
    t.click("go");
    assert_eq!(t.eval("clicks.join()"), "go:go,outer:outer:go,doc:outer:true");
    assert_eq!(t.eval("[document.activeElement===outer,or.activeElement===inner,ir.activeElement===go,go.matches(':focus')].join()"), "true,true,true,true");
    t.click("or.querySelector('p')");
    assert_eq!(t.eval("[document.activeElement===document.body,ir.activeElement].join()"), "true,");
    t.clean();
}

#[test]
fn adversarial_shadow_ce_dos_caps_and_stress_gc() {
    let config = RuntimeConfig { max_shadow_depth: 4, max_custom_elements: 3, max_adopted_stylesheets: 2, max_dom_nodes: 2000, ..Default::default() };
    let mut t = Site::default().tab(config);
    t.page.set_stress_gc(true);
    t.load("<p>caps</p>");
    assert_eq!(t.eval("var root=document.body,depth=0,err;try{for(;depth<10;depth++){var d=document.createElement('div');root.appendChild(d);root=d.attachShadow({mode:'open'})}}catch(e){err=e.name}[depth<10,err].join()"), "true,RangeError");
    assert_eq!(t.eval("var made=0,cerr;try{for(;made<10;made++)customElements.define('cap-'+made,class extends HTMLElement{})}catch(e){cerr=e.name}[made,cerr].join()"), "3,QuotaExceededError");
    assert_eq!(t.eval("var host=document.createElement('div'),sr=host.attachShadow({mode:'open'}),sheets=[1,2,3].map(()=>new CSSStyleSheet());\
        sr.adoptedStyleSheets=sheets.slice(0,2);var aerr;try{sr.adoptedStyleSheets=sheets}catch(e){aerr=e.name}[aerr,sr.adoptedStyleSheets.length].join()"), "QuotaExceededError,2");
    // Sheets a generator makes on the fly stay alive while it runs on to the next.
    assert_eq!(t.eval("function* fresh(){for(let i=0;i<2;i++){yield new CSSStyleSheet();for(let j=0;j<64;j++)[{j}]}}\
        sr.adoptedStyleSheets=fresh();var got=sr.adoptedStyleSheets;got.forEach((s,i)=>s.replaceSync('.g'+i+'{}'));\
        [got.length,got[0]!==got[1],got.every(s=>s instanceof CSSStyleSheet),got.map(s=>s.cssRules[0].cssText).join(' ')].join('|')"), "2|true|true|.g0 { } .g1 { }");
    assert_eq!(t.eval("var big=document.createElement('div');for(let i=0;i<100;i++)big.appendChild(document.createElement('i'));var clones=[],kerr;\
        try{for(let i=0;i<40;i++)clones.push(big.cloneNode(true))}catch(e){kerr=e.name}[clones.length<40,kerr].join()"), "true,RangeError");
    t.eval("big=clones=null;0");
    t.page.collect_garbage();
    // A throwing constructor fails the upgrade, is reported once and leaves the page running.
    t.load(r#"<bad-el id="bad"></bad-el><script>var calls=0;</script>"#);
    t.eval("class Bad extends HTMLElement{constructor(){super();calls++;throw new Error('boom')}};customElements.define('bad-el',Bad);0");
    t.idle();
    assert_eq!(t.errors(), 1, "console {:?}", t.console);
    // The prototype is already set by super() when the constructor throws; the element stays undefined.
    assert_eq!(t.eval("var bad=document.getElementById('bad');[calls,bad instanceof Bad,bad.matches(':defined'),customElements.get('bad-el')===Bad,1+1].join()"), "1,true,false,true,2");
    let nodes = t.page.dom().node_count();
    t.eval("customElements.define('gc-el',class extends HTMLElement{constructor(){super();var r=this.attachShadow({mode:'open'});\
        r.innerHTML='<p>x<b>y</b></p><slot></slot>';var self=this;r.firstChild.addEventListener('click',()=>self.hit=r)}});\
        for(let i=0;i<100;i++){var e=document.createElement('gc-el');e.append('light');document.body.appendChild(e);e.remove()}e=null;0");
    t.page.collect_garbage();
    t.idle();
    t.page.collect_garbage();
    assert_eq!(t.page.dom().node_count(), nodes, "detached shadow custom elements are reclaimed");
    assert_eq!(t.errors(), 1);
    // A `then` getter on the constructor runs script while the first whenDefined promise settles.
    t.eval("var wd=[];class Thenish extends HTMLElement{static get then(){for(let j=0;j<64;j++)[{j}];return undefined}};\
        for(let i=0;i<3;i++)customElements.whenDefined('then-el').then(c=>wd.push(c===Thenish));customElements.define('then-el',Thenish);0");
    t.until("wd.length===3");
    assert_eq!(t.eval("wd.join()"), "true,true,true");
}

#[test]
fn integrated_lit_style_web_components_esm_app() {
    let mut site = Site::default();
    site.js("/theme.js", "export const sheet = new CSSStyleSheet();\nsheet.replaceSync(':host{display:block;margin:2px} .v{font-weight:bold}');");
    site.js("/components/metric-card.js", &format!(r#"import {{ sheet }} from 'theme';
export class MetricCard extends HTMLElement {{
  static get observedAttributes() {{ return ['value']; }}
  constructor() {{
    super();
    const root = this.attachShadow({{ mode: 'open' }});
    root.adoptedStyleSheets = [sheet];
    root.innerHTML = '<style>:host{{padding:4px}} ::slotted([slot=note]){{color:rgb(0,128,0)}}</style><div class="card"><span class="l"></span><span class="v"></span><slot name="note"></slot></div>';
    const icon = document.createElementNS('{SVG_NS}', 'svg');
    for (const [k, v] of [['width', '12'], ['height', '12'], ['viewBox', '0 0 12 12']]) icon.setAttribute(k, v);
    const dot = document.createElementNS('{SVG_NS}', 'circle');
    dot.setAttribute('cx', '6'); dot.setAttribute('cy', '6'); dot.setAttribute('r', '5');
    icon.append(dot);
    const card = root.querySelector('.card');
    card.prepend(icon);
    card.style.display = 'flex';
    card.style.borderRadius = '6px';
    card.style.gap = '4px';
  }}
  connectedCallback() {{ this.render(); }}
  attributeChangedCallback() {{ this.render(); }}
  render() {{
    this.shadowRoot.querySelector('.l').textContent = this.getAttribute('label');
    this.shadowRoot.querySelector('.v').textContent = this.getAttribute('value');
  }}
  bump() {{
    this.setAttribute('value', String(Number(this.getAttribute('value')) + 1));
    this.dispatchEvent(new CustomEvent('metric-change', {{ bubbles: true, composed: true, detail: this.getAttribute('label') }}));
  }}
}}
customElements.define('metric-card', MetricCard);"#));
    site.js("/components/app-shell.js", r#"export class AppShell extends HTMLElement {
  constructor() {
    super();
    this.changes = [];
    this.attachShadow({ mode: 'open' }).innerHTML = '<style>:host{display:block} header{font-weight:bold}</style><header>Dashboard</header><slot></slot><footer></footer>';
    this.addEventListener('metric-change', e => this.changes.push(e.detail + ':' + e.target.tagName + ':' + e.composedPath()[0].tagName));
  }
  connectedCallback() {
    const doc = new DOMParser().parseFromString('<p class="tip">Parsed tip</p>', 'text/html');
    this.shadowRoot.querySelector('footer').append(document.importNode(doc.body.firstChild, true));
  }
}
customElements.define('app-shell', AppShell);"#);
    site.js("/app.js", "import { MetricCard } from 'components/metric-card.js';\nimport 'components/app-shell.js';\n\
        document.querySelector('metric-card').bump();\nwindow.ready = document.querySelector('metric-card') instanceof MetricCard;");
    let mut t = site.page(r#"<script type="importmap">{"imports":{"components/":"/components/","theme":"/theme.js"}}</script>
        <app-shell id="shell"><metric-card label="Users" value="42"><span slot="note">up</span></metric-card><metric-card label="Load" value="7"></metric-card></app-shell>
        <script type="module" src="/app.js"></script>"#);
    t.until("window.ready===true");
    assert_eq!(t.eval("document.getElementById('shell').changes.join()"), "Users:METRIC-CARD:METRIC-CARD");
    assert_eq!(t.eval("var m=document.querySelector('metric-card'),card=m.shadowRoot.querySelector('.card');\
        [card.style.borderRadius,card.style.gap,getComputedStyle(m).marginTop,getComputedStyle(m.querySelector('[slot]')).color,m.shadowRoot.adoptedStyleSheets.length].join('|')"),
        "6px|4px|2px|rgb(0, 128, 0)|1");
    in_order(&t.texts(), &["Dashboard", "Users", "43", "up", "Load", "7", "Parsed tip"]);
    assert_eq!(t.svgs(), 2, "each card paints its SVG icon");
    t.clean();
}

#[test]
fn detached_shadow_adopted_sheet_cycle_collects() {
    let mut t = Site::default().page("<p>gc</p>");
    let nodes = t.page.dom().node_count();
    // Each detached root is reachable only from its own sheet's expando.
    t.eval("(function(){for(let i=0;i<20;i++){var h=document.createElement('div'),sr=h.attachShadow({mode:'open'});\
        sr.innerHTML='<p>x</p>';var s=new CSSStyleSheet();s.expando=sr;sr.adoptedStyleSheets=[s]}})();0");
    t.page.collect_garbage();
    t.idle();
    t.page.collect_garbage();
    assert_eq!(t.page.dom().node_count(), nodes, "a detached shadow root and its adopted sheet collect together");
    // A connected root keeps its adopted sheet alive with no script reference.
    t.eval("(function(){var h=document.createElement('div');h.id='h';document.body.appendChild(h);var sr=h.attachShadow({mode:'open'});\
        var s=new CSSStyleSheet();s.replaceSync('p{color:rgb(0, 128, 0)}');sr.adoptedStyleSheets=[s];sr.innerHTML='<p id=q>y</p>'})();0");
    t.page.collect_garbage();
    t.idle();
    t.page.collect_garbage();
    assert_eq!(t.eval("var r=document.getElementById('h').shadowRoot;[r.adoptedStyleSheets.length,getComputedStyle(r.getElementById('q')).color].join()"),
        "1,rgb(0, 128, 0)");
}

#[test]
fn moving_a_custom_element_reuses_its_wrappers_during_reactions() {
    let mut t = Site::default().page("<section><x-item><form></form>text</x-item></section><aside><i></i></aside>");
    assert_eq!(t.eval(r#"(() => {
        const from = document.querySelector('section'), to = document.querySelector('aside');
        const item = from.firstChild, form = item.firstChild, log = [];
        class Item extends HTMLElement {
            connectedCallback() { log.push(this === item && this instanceof Item && this.lastElementChild === form); }
            disconnectedCallback() { log.push(this === item && this.parentNode === to && to.contains(form)); }
        }
        customElements.define('x-item', Item);
        const observer = new MutationObserver(() => {});
        observer.observe(document.body, {subtree:true, childList:true});
        to.insertBefore(item, to.firstChild);
        const [removal, insertion] = observer.takeRecords();
        return [...log, removal.removedNodes[0] === item, insertion.addedNodes[0] === item,
            to.firstChild.nextSibling.previousSibling === item, item.tagName, from.contains(item)].join();
    })()"#), "true,true,true,true,true,true,X-ITEM,false");
    t.clean();
}

#[test]
fn custom_element_nested_cereactions_and_per_element_queue() {
    let mut t = Site::default().page("<div id='host'></div><template id='tpl'><x-leaf></x-leaf></template>");
    assert_eq!(
        t.eval(r#"(() => {
            const log = [];
            class XLeaf extends HTMLElement {
                constructor() { super(); log.push('leaf:ctor'); }
                connectedCallback() { log.push('leaf:conn:' + this.childElementCount); const s = document.createElement('span'); this.appendChild(s); }
                disconnectedCallback() { log.push('leaf:disc'); this.innerText = ''; }
            }
            class XMid extends HTMLElement {
                connectedCallback() { log.push('mid:conn'); }
                disconnectedCallback() { log.push('mid:disc'); }
            }
            class XOuter extends HTMLElement {
                connectedCallback() {
                    log.push('outer:conn:start');
                    const mid = this.querySelector('x-mid');
                    if (mid) {
                        mid.remove();
                        this.appendChild(mid);
                    }
                    log.push('outer:conn:end');
                }
            }
            customElements.define('x-leaf', XLeaf);
            customElements.define('x-mid', XMid);
            customElements.define('x-outer', XOuter);
            // Cloning inert template contents must not prematurely upgrade.
            const inertClone = document.getElementById('tpl').content.cloneNode(true);
            const upgradedInInert = inertClone.firstElementChild instanceof XLeaf;
            // Inserting outer -> outer.connectedCallback detaches & re-inserts mid -> leaf must end with 1 child, not 2.
            const outer = document.createElement('x-outer');
            const mid = document.createElement('x-mid');
            const leaf = document.createElement('x-leaf');
            mid.appendChild(leaf);
            outer.appendChild(mid);
            log.length = 0;
            document.getElementById('host').appendChild(outer);
            return [upgradedInInert, leaf.childElementCount, log.join(',')].join('|');
        })()"#),
        "false|1|outer:conn:start,mid:conn,mid:disc,leaf:conn:0,leaf:disc,mid:conn,leaf:conn:0,outer:conn:end"
    );
    t.clean();
}
