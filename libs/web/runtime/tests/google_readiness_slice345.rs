#![forbid(unsafe_code)]

use makepad_web_css::RuleOriginKind;
use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{ClipboardPayload, FixedTextMeasurer, MemoryClipboardHost, PageCommand, PageEvent, Size, WebInputEvent};
use std::sync::Arc;
use std::time::Duration;

const BASE: &str = "https://page.test/start";
const SVG: &str = "data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20width='7'%20height='3'%3E%3C/svg%3E";

struct Tab {
    page: PageSession,
    clip: Arc<MemoryClipboardHost>,
}

impl Tab {
    fn new(html: &str, routes: &[(&str, &str, &str)], csp: Option<&str>) -> Self {
        let clip = Arc::new(MemoryClipboardHost::default());
        let profile = if csp.is_some() { RuntimeConfig::chromium_macos() } else { RuntimeConfig::default() };
        let config = RuntimeConfig { clipboard_host: Some(clip.clone()), ..profile };
        let mut mock = MockTransport::default();
        for (addr, mime, body) in [(BASE, "text/html", html)].into_iter().chain(routes.iter().copied()) {
            let url = Url::parse_with_base(addr, &Url::parse(BASE).unwrap()).unwrap();
            let mut response = RawHttpResponse::new(200, body.as_bytes());
            response.headers.push(("content-type".into(), mime.into()));
            if let Some(policy) = csp.filter(|_| addr == BASE) {
                response.headers.push(("content-security-policy".into(), policy.into()));
            }
            mock.insert("GET", &url, response);
        }
        let page = PageSession::with_transport(Size::new(800., 400.), config, mock);
        let mut tab = Self { page, clip };
        tab.command(PageCommand::Navigate { url: BASE.into() });
        tab.idle();
        tab
    }

    fn idle(&mut self) { self.page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(3)); }

    fn command(&mut self, cmd: PageCommand) -> Option<String> {
        self.page.handle_command(cmd, &mut FixedTextMeasurer).into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                assert!(ok, "script threw {value} at {}", self.page.url()); Some(value)
            }
            _ => None,
        })
    }

    fn js(&mut self, source: &str) -> String {
        let event = PageCommand::EvalJs { id: 1, source: source.into() };
        self.command(event).unwrap_or_else(|| panic!("missing result for {source}"))
    }

    fn wait_for(&mut self, expression: &str) {
        let until = std::time::Instant::now() + Duration::from_secs(3);
        while self.js(expression) != "true" {
            assert!(std::time::Instant::now() < until, "timed out waiting for {expression}, top URL {}, messages {}",
                self.page.url().to_string(), self.js("JSON.stringify(window.messages)"));
            self.page.tick(false, &mut FixedTextMeasurer);
            std::thread::yield_now();
        }
    }

    fn input(&mut self, event: WebInputEvent) { self.command(PageCommand::Input(event)); }

    fn key(&mut self, key: &str, meta: bool, shift: bool) {
        self.input(WebInputEvent::KeyDown { key: key.into(), code: String::new(), ctrl: false, alt: false, meta, shift });
    }

    fn resize(&mut self, width: f32, dpi: f32) {
        self.input(WebInputEvent::Resize { width, height: 400., dpi });
        self.idle();
    }
}

#[test]
fn button_type_defaults_to_submit_and_js_value_submits() {
    let mut t = Tab::new("<form action=/save><button id=b name=choice>Accept</button></form>",
        &[("/save?choice=yes", "text/html", "<title>saved</title>")], None);
    assert_eq!(t.js("b.type"), "submit");
    assert_eq!(t.js("b.type='BuTtOn'; var a=b.type; b.type='unknown'; a+'|'+b.type"), "button|submit");
    t.js("b.value='yes'; b.click()");
    t.idle();
    assert_eq!(t.js("document.title"), "saved");
}

#[test]
fn hidden_input_and_button_value_reflects_attribute() {
    let mut t = Tab::new("<input id=h type=hidden><button id=b></button><input id=q>", &[], None);
    assert_eq!(t.js("h.value='h'; b.value='b'; q.value='typed'; [h.getAttribute('value'),b.getAttribute('value'),q.hasAttribute('value')].join()"), "h,b,false");
    assert_eq!(t.js("h.setAttribute('value','new'); b.removeAttribute('value'); [h.value,b.value,q.value].join()"), "new,,typed");
}

#[test]
fn shadow_dom_form_collects_fields_and_submits() {
    let mut t = Tab::new("<form id=f><input name=wrong value=outside></form><div id=host></div>",
        &[("/find?q=rust&go=yes&extra=ok", "text/html", "<title>shadow result</title>")], None);
    t.js("var root=host.attachShadow({mode:'open'}); root.innerHTML='<form id=f action=/find><input name=q value=rust><button name=go value=yes>go</button></form><input form=f name=extra value=ok>'; root.querySelector('button').click()");
    t.idle();
    assert_eq!(t.js("document.title"), "shadow result");
}

#[test]
fn textarea_cmd_a_copy_cut_paste_ime_and_enter_no_double_newline() {
    let mut t = Tab::new("<textarea id=q maxlength=6></textarea><input id=i><input id=p type=password>", &[], None);
    t.js("q.value='a😀b'; q.focus(); var log=[]; q.addEventListener('beforeinput',e=>log.push(e.inputType)); q.addEventListener('input',e=>log.push(e.inputType))");
    t.key("a", true, false);
    assert_eq!(t.js("[q.selectionStart,q.selectionEnd].join()"), "0,4");
    t.input(WebInputEvent::Copy);
    assert_eq!(t.clip.current(), ClipboardPayload::text("a😀b"));
    t.key("ArrowRight", false, false);
    t.key("ArrowLeft", false, true);
    t.key("ArrowLeft", false, true);
    assert_eq!(t.js("[q.selectionStart,q.selectionEnd,q.selectionDirection].join()"), "1,4,backward");
    t.input(WebInputEvent::Cut);
    assert_eq!(t.clip.current(), ClipboardPayload::text("😀b"));
    assert_eq!(t.js("q.value+'|'+log.join()"), "a|deleteByCut,deleteByCut");
    t.key("Home", false, true);
    t.input(WebInputEvent::Paste { text: Some("kitten".into()), html: None, png: None });
    assert_eq!(t.js("q.value+'|'+log.slice(-2).join()"), "kitten|insertFromPaste,insertFromPaste");
    t.key("a", true, false);
    t.input(WebInputEvent::CompositionStart);
    t.input(WebInputEvent::CompositionUpdate { text: "か".into() });
    t.input(WebInputEvent::CompositionEnd { text: "漢".into() });
    t.key("Enter", false, false);
    t.input(WebInputEvent::TextInput { text: "\n".into() });
    assert_eq!(t.js("JSON.stringify(q.value)"), "\"漢\\n\"");
    t.js("i.value='x😀'; i.focus()");
    t.key("Home", false, false);
    t.key("End", false, true);
    t.input(WebInputEvent::TextInput { text: "z".into() });
    assert_eq!(t.js("i.value"), "z");
    t.js("i.value='q😀z'; i.setSelectionRange(1,3)");
    t.key("Backspace", false, false);
    assert_eq!(t.js("[i.value,i.selectionStart,i.selectionEnd].join()"), "qz,1,1");
    t.js("i.setSelectionRange(0,1); i.readOnly=true");
    t.input(WebInputEvent::Cut);
    assert_eq!(t.js("i.value"), "qz");
    assert_eq!(t.clip.current(), ClipboardPayload::text("q"));
    t.js("p.value='private'; p.focus()");
    t.key("a", true, false);
    t.input(WebInputEvent::Copy);
    assert_eq!(t.clip.current(), ClipboardPayload::text("q"));
    t.input(WebInputEvent::Cut);
    assert_eq!((t.js("p.value"), t.clip.current()), ("private".to_string(), ClipboardPayload::text("q")),
        "a password's cut copies nothing and so removes nothing");
}

#[test]
fn iframe_properties_use_the_document_url_base_and_referrer() {
    let mut t = Tab::new("<script>window.messages=[]; window.addEventListener('message',e=>messages.push(e.data))</script>\
        <iframe src='https://frame.test/a/doc'></iframe>", &[
        ("https://frame.test/a/doc", "text/html", "<base href='/assets/'><form action=Send></form><a href='go'></a><img src='x'>\
            <script>var d=document; parent.postMessage([d.domain,d.referrer,d.querySelector('form').action,\
            d.querySelector('a').href,d.querySelector('img').src].join('|'),'*');\
            window.addEventListener('message',()=>{d.location='next'})</script>"),
        ("https://frame.test/assets/next", "text/html", "<script>parent.postMessage('arrived','*')</script>"),
    ], None);
    t.wait_for("Array.isArray(window.messages) && messages.length>0");
    assert_eq!(t.js("messages[0]"), "frame.test|https://page.test/|https://frame.test/assets/Send|https://frame.test/assets/go|https://frame.test/assets/x");
    t.js("frames[0].postMessage('navigate','*')");
    t.wait_for("Array.isArray(window.messages) && messages.indexOf('arrived')>=0");
    assert_eq!(t.js("location.href"), BASE);
}

#[test]
fn iframe_srcdoc_checks_trusted_html_before_mutation() {
    let mut t = Tab::new("<iframe id=f srcdoc='<title>original</title>'></iframe>", &[],
        Some("require-trusted-types-for 'script'; trusted-types test"));
    assert_eq!(t.js("try { f.srcdoc='untrusted'; 'accepted' } catch(e) { e.name }"), "TypeError");
    assert_eq!(t.js("f.srcdoc"), "<title>original</title>");
    t.js("var policy=trustedTypes.createPolicy('test',{createHTML:s=>s}); f.srcdoc=policy.createHTML('<title>trusted</title>')");
    t.idle();
    assert_eq!(t.js("f.contentDocument.title"), "trusted");
}

#[test]
fn srcset_parser_handles_density_width_and_data_url_commas() {
    let mut t = Tab::new(&format!("<img id=i srcset=\"{SVG} 1x, bad 2w 2x, /large 2x\">"), &[], None);
    assert_eq!(t.js("i.naturalWidth"), "7");
    assert!(t.js("i.currentSrc").starts_with("data:image/svg+xml,"));
    t.js("i.srcset='bad 1w 2x, small 200w, large 400w'; i.sizes='(max-width: 500px) 25vw, 20em'");
    assert_eq!(t.js("i.currentSrc"), "https://page.test/large");
    t.resize(400., 1.);
    assert_eq!(t.js("i.currentSrc"), "https://page.test/small");
}

#[test]
fn picture_source_selects_dark_mode_and_webp_and_skips_avif() {
    let mut t = Tab::new("<picture><source type='image/avif' srcset=/skip><source id=d media='(prefers-color-scheme: dark)' type='image/webp' srcset=/dark><source id=l srcset=/light><img id=i src=/fallback><source srcset=/after></picture>", &[], None);
    assert_eq!(t.js("i.currentSrc"), "https://page.test/light");
    t.command(PageCommand::SetDarkMode(true));
    assert_eq!(t.js("i.currentSrc"), "https://page.test/dark");
    assert_eq!(t.js("d.srcset='/replacement'; i.currentSrc"), "https://page.test/replacement");
    assert_eq!(t.js("d.type='image/avif'; l.removeAttribute('srcset'); i.currentSrc"), "https://page.test/fallback");
}

#[test]
fn img_srcset_only_without_src_loads_and_sets_current_src() {
    let mut t = Tab::new("<base href='/assets/'><img id=i srcset='only.svg 1x'>", &[
        ("/assets/only.svg", "image/svg+xml", "<svg xmlns='http://www.w3.org/2000/svg' width='11' height='9'/>")
    ], None);
    assert_eq!(t.js("[i.currentSrc,i.complete,i.naturalWidth,i.naturalHeight].join()"), "https://page.test/assets/only.svg,true,11,9");
}

#[test]
fn img_srcset_picks_2x_candidate_at_hidpi_and_updates_on_resize() {
    let mut t = Tab::new("<img id=i src=low.svg srcset='hi.svg 2x'>", &[
        ("low.svg", "image/svg+xml", "<svg xmlns='http://www.w3.org/2000/svg' width='4' height='4'/>"),
        ("hi.svg", "image/svg+xml", "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'/>"),
    ], None);
    assert_eq!(t.js("i.currentSrc"), "https://page.test/low.svg");
    t.resize(800., 2.);
    t.wait_for("i.complete && i.naturalWidth>0");
    assert_eq!(t.js("[i.currentSrc,i.complete,i.naturalWidth>0].join()"), "https://page.test/hi.svg,true,true");
    t.resize(800., 1.);
    assert_eq!(t.js("i.currentSrc"), "https://page.test/low.svg");
}

#[test]
fn iframe_devtools_sheet_origins_and_inline_edit() {
    let mut t = Tab::new("<iframe src=/child></iframe>", &[
        ("/child", "text/html", "<link rel=stylesheet href=/linked.css><style>#child{width:7px}</style><div id=child>item</div>"),
        ("/linked.css", "text/css", "#child{height:5px}")
    ], None);
    let id = t.page.devtools_dom_snapshot(50).nodes.iter().find(|n| n.id_attr=="child").unwrap().node_id;
    let rules = t.page.devtools_matched_rules(id).rules;
    assert!(rules.iter().any(|r| r.origin == RuleOriginKind::InlineStyleTag(1)));
    assert!(rules.iter().any(|r| r.origin == RuleOriginKind::ExternalStylesheet("https://page.test/linked.css".into())));
    t.page.devtools_set_inline_style_attr(id, "width: 12px", &mut FixedTextMeasurer);
    assert_eq!(t.page.devtools_node_styles(id).1.unwrap().content_box.width, 12.);
}

#[test]
fn render_profile_only_revises_changed_counters_and_current_samples() {
    let mut t = Tab::new("<div id=box style='width:1px;height:20px;background:red'></div>", &[], None);
    t.page.devtools_set_perf_monitoring(true);
    t.js("box.style.width='10px'");
    let profile = |p: &mut PageSession, us| p.devtools_record_render_profile(us, 2, 3, 10., 20., 30., 0, 1);
    profile(&mut t.page, 1);
    let revision = t.page.devtools_perf_revision();
    profile(&mut t.page, 1);
    assert_eq!(t.page.devtools_perf_revision(), revision);
    t.page.devtools_set_perf_monitoring(false);
    t.page.devtools_start_perf_recording();
    t.js("box.style.width='20px'");
    profile(&mut t.page, 9);
    assert_eq!(t.page.devtools_perf_rolling().0.last().unwrap().phases.raster_plan_us, 1);
    assert_eq!(t.page.devtools_stop_perf_recording().frames.last().unwrap().phases.raster_plan_us, 9);
}

#[test]
fn devtools_inline_edit_finishes_forced_layout_accounting() {
    let mut t = Tab::new("<div id=box>box</div><x-watch id=watch></x-watch>", &[], None);
    t.js("customElements.define('x-watch',class extends HTMLElement { static get observedAttributes(){return ['style']} \
        attributeChangedCallback(){for(let width of [10,20,30]){box.style.width=width+'px';box.offsetWidth}} })");
    let id = t.page.devtools_dom_snapshot(50).nodes.iter().find(|n| n.id_attr == "watch").unwrap().node_id;
    t.page.devtools_start_perf_recording();
    t.page.devtools_set_inline_style_attr(id, "display:block", &mut FixedTextMeasurer);
    let trace = t.page.devtools_stop_perf_recording();
    assert_eq!(trace.layout_thrash.len(), 1, "the inspector edit closes its own turn");
    assert!(trace.layout_thrash[0].forced_layouts >= 2);
}
