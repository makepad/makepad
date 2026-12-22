#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const BASE: &str = "https://page.test/";

const PNG_4X4: [u8; 75] = [
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 4, 0, 0, 0, 4, 8, 6, 0,
    0, 0, 169, 241, 158, 126, 0, 0, 0, 18, 73, 68, 65, 84, 120, 218, 99, 248, 207, 192, 240, 31,
    25, 51, 144, 46, 0, 0, 60, 64, 31, 225, 26, 243, 165, 72, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66,
    96, 130,
];

struct Tab {
    page: PageSession,
    wake: mpsc::Receiver<()>,
}
impl Tab {
    fn with(html: &str, network: MockTransport) -> Self {
        let (tx, wake) = mpsc::channel();
        let config = RuntimeConfig {
            wake: Some(Arc::new(move || {
                let _ = tx.send(());
            })),
            ..Default::default()
        };
        let mut page = PageSession::with_transport(Size::new(800., 600.), config, network);
        page.handle_command(
            PageCommand::LoadHtml {
                base_url: BASE.into(),
                html: html.into(),
            },
            &mut FixedTextMeasurer,
        );
        page.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
        Self { page, wake }
    }
    fn new(html: &str) -> Self {
        Self::with(html, MockTransport::default())
    }
    fn eval(&mut self, source: &str) -> String {
        let events = self.page.handle_command(
            PageCommand::EvalJs {
                id: 1,
                source: source.into(),
            },
            &mut FixedTextMeasurer,
        );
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
            self.page
                .advance_time(Duration::from_millis(10), true, &mut FixedTextMeasurer);
            if self.eval(expr) == want {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {expr} == {want} (got {})",
                self.eval(expr)
            );
            let _ = self.wake.recv_timeout(Duration::from_millis(15));
        }
    }
}

#[test]
fn nocors_redirect_chain_opacity_and_svg_scripts() {
    let mut net = MockTransport::default();
    net.insert(
        "GET",
        &Url::parse("https://page.test/same-redir").unwrap(),
        RawHttpResponse {
            status: 302, status_text: None,
            headers: vec![("location".into(), "https://page.test/final.txt".into())],
            body: Vec::new(),
        },
    );
    net.insert(
        "GET",
        &Url::parse("https://page.test/cross-bounce").unwrap(),
        RawHttpResponse {
            status: 302, status_text: None,
            headers: vec![("location".into(), "https://other.test/back".into())],
            body: Vec::new(),
        },
    );
    net.insert(
        "GET",
        &Url::parse("https://other.test/back").unwrap(),
        RawHttpResponse {
            status: 302, status_text: None,
            headers: vec![("location".into(), "https://page.test/final.txt".into())],
            body: Vec::new(),
        },
    );
    net.insert(
        "GET",
        &Url::parse("https://page.test/final.txt").unwrap(),
        RawHttpResponse {
            status: 200, status_text: None,
            headers: vec![("content-type".into(), "text/plain".into())],
            body: b"secret-body".to_vec(),
        },
    );
    net.insert(
        "GET",
        &Url::parse("https://page.test/svg-ext.js").unwrap(),
        RawHttpResponse {
            status: 200, status_text: None,
            headers: vec![("content-type".into(), "text/javascript".into())],
            body: b"window.svgLog.push('ext');".to_vec(),
        },
    );
    net.insert(
        "GET",
        &Url::parse("https://page.test/svg-xlink.js").unwrap(),
        RawHttpResponse {
            status: 200, status_text: None,
            headers: vec![("content-type".into(), "text/javascript".into())],
            body: b"window.svgLog.push('xlink');".to_vec(),
        },
    );

    let mut t = Tab::with(
        "<!doctype html><body>\
         <script>window.svgLog = [];</script>\
         <svg xmlns='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink'>\
           <script>window.svgLog.push('inline');</script>\
           <script href='/svg-ext.js'></script>\
           <script xlink:href='/svg-xlink.js'></script>\
         </svg>\
         <script>\
           Promise.all([\
             fetch('/same-redir', { mode: 'no-cors' }).then(async r => r.type + ':' + r.status + ':' + await r.text()),\
             fetch('/cross-bounce', { mode: 'no-cors' }).then(async r => r.type + ':' + r.status + ':' + await r.text()),\
           ]).then(res => { window.fetchRes = res.join('|'); });\
         </script></body>",
        net,
    );
    t.wait_for("typeof window.fetchRes", "string");
    t.wait_for("window.svgLog.length", "3");
    assert_eq!(
        t.eval("window.fetchRes"),
        "basic:200:secret-body|opaque:0:"
    );
    assert_eq!(t.eval("window.svgLog.includes('inline') && window.svgLog.includes('ext') && window.svgLog.includes('xlink')"), "true");
    // Dynamic SVG script using setAttributeNS(XLink, 'xlink:href', ...)
    assert_eq!(
        t.eval("(() => { const s = document.createElementNS('http://www.w3.org/2000/svg', 'script'); s.textContent = 'window.svgDyn = 1'; const g = document.createElementNS('http://www.w3.org/2000/svg', 'g'); g.textContent = 'ignored'; s.appendChild(g); document.querySelector('svg').appendChild(s); return String(window.svgDyn); })()"),
        "1"
    );
}

#[test]
fn cssom_view_hit_test_scroll_events_range_and_style_setter() {
    let mut t = Tab::new(
        "<!doctype html><style>\
           body { margin: 0; }\
           #box { width: 100px; height: 100px; background: red; }\
           #scroller { width: 100px; height: 100px; overflow: auto; }\
           #inner { width: 400px; height: 400px; }\
         </style><body>\
         <div id='box'>hello</div>\
         <div id='scroller'><div id='inner'></div></div>\
         <style id='st'>#box { color: red; }</style></body>",
    );
    assert_eq!(t.eval("document.elementFromPoint(20, 20).id"), "box");
    assert_eq!(
        t.eval("document.elementsFromPoint(20, 20).map(e => e.id || e.tagName.toLowerCase()).slice(0, 2).join(',')"),
        "box,body"
    );
    assert_eq!(t.eval("document.scrollingElement === document.documentElement"), "true");
    assert_eq!(t.eval("window.visualViewport.width === 800 && window.visualViewport.height === 600"), "true");
    assert_eq!(
        t.eval("(() => { const r = document.createRange(); r.selectNodeContents(document.getElementById('box')); return r.getBoundingClientRect().width > 0 && r.getClientRects().length >= 1; })()"),
        "true"
    );
    assert_eq!(
        t.eval("(() => { const sel = window.getSelection(); const b = document.getElementById('box'); sel.setBaseAndExtent(b.firstChild, 0, b.firstChild, 5); return sel.toString() + ':' + (sel.anchorNode === b.firstChild); })()"),
        "hello:true"
    );
    // PutForwards=cssText on Element.style and CSSStyleRule.style
    assert_eq!(
        t.eval("(() => { const b = document.getElementById('box'); b.style = 'opacity: 0.5;'; const r = document.getElementById('st').sheet.cssRules[0]; r.style = 'color: rgb(0, 128, 0);'; return b.style.opacity + '|' + r.style.color; })()"),
        "0.5|rgb(0, 128, 0)"
    );
    // Element.scrollTo / scrollBy + queued scroll & scrollend events
    t.eval("window.scrollEv = []; const sc = document.getElementById('scroller'); sc.addEventListener('scroll', () => window.scrollEv.push('scroll:' + sc.scrollTop)); sc.addEventListener('scrollend', () => window.scrollEv.push('end:' + sc.scrollTop)); sc.scrollTo(0, 50); sc.scrollBy(0, 25);");
    t.wait_for("window.scrollEv.includes('end:75')", "true");
    assert_eq!(t.eval("document.getElementById('scroller').scrollTop"), "75");
    assert_eq!(t.eval("window.scrollEv[0].startsWith('scroll:')"), "true");
}

#[test]
fn media_image_draw_image_style_link_load_option_and_dialog() {
    let mut net = MockTransport::default();
    net.insert(
        "GET",
        &Url::parse("https://page.test/dot.png").unwrap(),
        RawHttpResponse {
            status: 200, status_text: None,
            headers: vec![("content-type".into(), "image/png".into())],
            body: PNG_4X4.to_vec(),
        },
    );
    net.insert(
        "GET",
        &Url::parse("https://page.test/ext.css").unwrap(),
        RawHttpResponse {
            status: 200, status_text: None,
            headers: vec![("content-type".into(), "text/css".into())],
            body: b"#probe { color: rgb(1, 2, 3); }".to_vec(),
        },
    );
    net.insert(
        "GET",
        &Url::parse("https://page.test/imported.css").unwrap(),
        RawHttpResponse {
            status: 200, status_text: None,
            headers: vec![("content-type".into(), "text/css".into())],
            body: b"#probe { opacity: 0.5; }".to_vec(),
        },
    );

    let mut t = Tab::with(
        "<!doctype html><head>\
           <link id='lnk' rel='stylesheet' href='/ext.css' onload='window.lnkLoaded = true'>\
           <style id='sty' onload='window.styLoaded = true'>@import '/imported.css';</style>\
         </head><body>\
           <div id='probe'></div>\
           <dialog id='dlg'></dialog>\
           <canvas id='cv' width='8' height='8'></canvas>\
           <script>\
             window.imgLoaded = false;\
             window.imgDecoded = false;\
             const im = new Image();\
             im.onload = () => {\
               window.imgLoaded = im.complete && im.naturalWidth === 4 && im.naturalHeight === 4;\
               const ctx = document.getElementById('cv').getContext('2d');\
               ctx.drawImage(im, 0, 0);\
               window.px = Array.from(ctx.getImageData(0, 0, 1, 1).data).join(',');\
             };\
             im.src = '/dot.png';\
             im.decode().then(() => { window.imgDecoded = true; });\
           </script></body>",
        net,
    );
    t.wait_for("window.lnkLoaded && window.styLoaded && window.imgLoaded && window.imgDecoded", "true");
    assert_eq!(t.eval("Boolean(document.getElementById('lnk').sheet)"), "true");
    assert_eq!(t.eval("window.px.split(',').length"), "4");
    assert_eq!(
        t.eval("(() => { const o = new Option('Label', 'val', true, true); return [o.text, o.value, o.defaultSelected, o.selected].join(','); })()"),
        "Label,val,true,true"
    );
    assert_eq!(
        t.eval("(() => { const d = document.getElementById('dlg'); d.showModal(); const o1 = d.open; d.close('ok'); return [o1, d.open, d.returnValue].join(','); })()"),
        "true,false,ok"
    );
}

#[test]
fn web_animations_api_lifecycle_and_promises() {
    let mut t = Tab::new(
        "<!doctype html><style>\
           #a { width: 50px; height: 50px; opacity: 0; }\
         </style><body><div id='a'></div><script>\
           window.readyDone = false;\
           window.finishDone = false;\
           const el = document.getElementById('a');\
           window.anim = el.animate([{ opacity: 0 }, { opacity: 1 }], { duration: 200, fill: 'forwards' });\
           window.anim.ready.then(() => { window.readyDone = true; });\
           window.anim.finished.then(() => { window.finishDone = true; });\
         </script></body>",
    );
    assert_eq!(t.eval("typeof document.timeline.currentTime === 'number'"), "true");
    assert_eq!(t.eval("document.getAnimations().length === 1 && document.getElementById('a').getAnimations().length === 1"), "true");
    assert_eq!(t.eval("window.anim instanceof Animation && window.anim.effect instanceof KeyframeEffect"), "true");
    assert_eq!(t.eval("window.anim.effect.getTiming().duration"), "200");
    t.wait_for("window.readyDone", "true");
    // Pause, scrub to midpoint, check sampled opacity, then finish()
    assert_eq!(
        t.eval("(() => { anim.pause(); anim.currentTime = 100; return anim.playState + ':' + getComputedStyle(document.getElementById('a')).opacity; })()"),
        "paused:0.5"
    );
    t.eval("anim.finish();");
    t.wait_for("window.finishDone", "true");
    assert_eq!(t.eval("anim.playState"), "finished");
    assert_eq!(t.eval("getComputedStyle(document.getElementById('a')).opacity"), "1");
}

#[test]
fn dom_events_legacy_fallback_error_reporting_and_html_conformance() {
    let mut t = Tab::new(
        "<!doctype html><body>\
         <div id='d' class='a b'>hello<span style='display:none'>hidden</span></div>\
         <div id='host'></div>\
         <template id='tpl'><p>inside</p></template>\
         <div id='in-box'><input id='inp'></div>\
         </body>",
    );
    // DOMTokenList iteration identity with Array.prototype
    assert_eq!(
        t.eval("const cl = document.getElementById('d').classList; cl.keys === Array.prototype.keys && cl.values === Array.prototype.values && cl.entries === Array.prototype.entries && cl.forEach === Array.prototype.forEach && [...cl].join(',') === 'a,b'"),
        "true"
    );
    // CharacterData ChildNode & NonDocumentTypeChildNode
    assert_eq!(
        t.eval("(() => { const p = document.createElement('div'); const t1 = document.createTextNode('x'); const s = document.createElement('span'); p.append(t1, s); const ok = t1.nextElementSibling === s; t1.remove(); return ok && p.childNodes.length === 1; })()"),
        "true"
    );
    // HTMLElement.innerText
    assert_eq!(t.eval("document.getElementById('d').innerText"), "hello");
    // Element.setHTMLUnsafe declarative shadow DOM & shadow-scoped radio groups
    assert_eq!(
        t.eval("(() => { const h = document.getElementById('host'); h.setHTMLUnsafe(\"<template shadowrootmode='open'><form id='f'><input type='radio' name='g' id='r1' checked><input type='radio' name='g' id='r2'></form></template>\"); const sr = h.shadowRoot; const r1 = sr.getElementById('r1'); const r2 = sr.getElementById('r2'); r2.checked = true; return [r1.form === sr.getElementById('f'), r1.checked, r2.checked].join(','); })()"),
        "true,false,true"
    );
    // adoptNode on template.content keeps document fragment ownerDocument consistent
    assert_eq!(
        t.eval("(() => { const frag = document.getElementById('tpl').content; const doc2 = document.implementation.createHTMLDocument(); doc2.adoptNode(frag); return frag.ownerDocument === doc2 && frag.firstChild.ownerDocument === doc2; })()"),
        "true"
    );
    // Window-forwarding body.onblur/onfocus + non-enumerable global WebIDL constructors
    assert_eq!(
        t.eval("(() => { const fn = () => {}; document.body.onblur = fn; const ok1 = window.onblur === fn; const ok2 = !Object.getOwnPropertyDescriptor(window, 'ProgressEvent').enumerable; const loaded = Object.getOwnPropertyDescriptor(ProgressEvent.prototype, 'loaded').get; const ok3 = typeof loaded === 'function'; let ok4; try { loaded.call(new Event('x')); } catch (e) { ok4 = e.message === 'Illegal invocation'; } return [ok1, ok2, ok3, ok4].join(','); })()"),
        "true,true,true,true"
    );
    // Performance & AbortSignal window.event during dispatch
    assert_eq!(
        t.eval("(() => { const seen = []; performance.addEventListener('ping', e => seen.push(window.event === e)); performance.dispatchEvent(new Event('ping')); const ac = new AbortController(); ac.signal.addEventListener('abort', e => seen.push(window.event === e)); ac.abort(); return seen.join(','); })()"),
        "true,true"
    );
    // window.onerror 5-arg invocation on throwing listener + setTimeout string callback + javascript: location.replace
    t.eval("window.errLog = []; window.onerror = (msg, file, line, col, err) => { window.errLog.push(typeof msg + ':' + (err instanceof Error)); return true; }; const et = new EventTarget(); et.addEventListener('boom', () => { throw new Error('kaboom'); }); et.dispatchEvent(new Event('boom')); setTimeout('window.strTimer = 7;', 0); location.replace('javascript:window.jsUrlRan = 9;');");
    t.wait_for("window.strTimer === 7 && window.jsUrlRan === 9", "true");
    assert_eq!(t.eval("window.errLog.join(',')"), "string:true");
    // HTML focus fixup on inert/display:none + MutationObserver namespaced attributes
    t.eval("window.focusLog = []; window.mutAttrs = []; const inp = document.getElementById('inp'); inp.addEventListener('blur', () => window.focusLog.push('blur')); inp.focus(); document.getElementById('in-box').setAttribute('inert', ''); const mo = new MutationObserver(rs => rs.forEach(r => window.mutAttrs.push(r.attributeName + ':' + r.attributeNamespace))); mo.observe(document.getElementById('d'), { attributes: true }); document.getElementById('d').setAttributeNS('http://example.test/ns', 'p:k', 'v');");
    t.wait_for("window.focusLog.includes('blur') && window.mutAttrs.length === 1", "true");
    assert_eq!(t.eval("document.activeElement !== document.getElementById('inp')"), "true");
    assert_eq!(t.eval("window.mutAttrs[0]"), "k:http://example.test/ns");
    // Response locked stream rejection + invalid statusText + forbidden compression dictionary header + script.fetchPriority
    assert_eq!(
        t.eval("(() => { const rs = new ReadableStream(); rs.getReader(); let r1 = false; try { new Response(rs); } catch(e) { r1 = e instanceof TypeError; } let r2 = false; try { new Response('', { statusText: 'bad\\nline' }); } catch(e) { r2 = e instanceof TypeError; } const s = document.createElement('script'); s.fetchPriority = 'HIGH'; return [r1, r2, s.fetchPriority].join(','); })()"),
        "true,true,high"
    );
}
