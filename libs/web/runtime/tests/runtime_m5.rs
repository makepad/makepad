use makepad_web_net::{
    decode_webfont, FontLimits, MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url,
};
use makepad_web_runtime::{FontHandle, PageSession, ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{
    FixedTextMeasurer, FontMetrics, FontSpec, PageCommand, PageEvent, Size, TextMeasurer,
};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const BASE: &str = "https://page.test/";
const WAIT: Duration = Duration::from_secs(4);
struct Network {
    mock: Arc<MockTransport>,
    gate: Option<Mutex<mpsc::Receiver<()>>>,
}
impl NetTransport for Network {
    fn round_trip(&self, r: &RawHttpRequest, l: &NetLimits) -> Result<RawHttpResponse, NetError> {
        if r.url.path() == "/held" {
            if let Some(gate) = &self.gate {
                gate.lock().unwrap().recv_timeout(WAIT).expect("held font released");
            }
        }
        self.mock.round_trip(r, l)
    }
}
#[derive(Default)]
struct FontAwareMeasurer {
    wide: Option<FontHandle>,
}
impl TextMeasurer for FontAwareMeasurer {
    fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics {
        FixedTextMeasurer.font_metrics(font)
    }
    fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32 {
        if self.wide.is_some() && font.families.iter().any(|f| &**f == "WideWebFont") {
            text.chars().count() as f32 * font.size_px * 2.
        } else {
            FixedTextMeasurer.measure_width(font, text)
        }
    }
}
struct Tab {
    page: PageSession,
    mock: Arc<MockTransport>,
    wake: mpsc::Receiver<()>,
    ops: Vec<ResourceOp>,
    measurer: FontAwareMeasurer,
}
impl Tab {
    fn with(config: RuntimeConfig, mock: MockTransport, gate: Option<mpsc::Receiver<()>>) -> Self {
        let mock = Arc::new(mock);
        let (tx, wake) = mpsc::channel();
        let config = RuntimeConfig {
            wake: Some(Arc::new(move || {
                let _ = tx.send(());
            })),
            ..config
        };
        let page = PageSession::with_transport(
            Size::new(800., 400.),
            config,
            Network { mock: mock.clone(), gate: gate.map(Mutex::new) },
        );
        Self { page, mock, wake, ops: vec![], measurer: Default::default() }
    }
    fn new(mock: MockTransport, html: &str) -> Self {
        let mut tab = Self::with(Default::default(), mock, None);
        tab.load(html);
        tab
    }
    fn collect(&mut self, events: Vec<RuntimeEvent>) -> Option<String> {
        let mut value = None;
        for e in events {
            match e {
                RuntimeEvent::Resource(op) => self.ops.push(op),
                RuntimeEvent::Page(PageEvent::EvalResult { ok, value: v, .. }) => {
                    assert!(ok, "script threw {v}");
                    value = Some(v);
                }
                _ => {}
            }
        }
        value
    }
    fn load(&mut self, html: &str) {
        let e = self
            .page
            .handle_command(PageCommand::LoadHtml { base_url: BASE.into(), html: html.into() }, &mut self.measurer);
        self.collect(e);
    }
    fn idle(&mut self) {
        let e = self.page.poll_until_idle(&mut self.measurer, WAIT);
        self.collect(e);
        assert!(!self.page.is_loading(), "navigation did not settle");
    }
    fn eval(&mut self, s: &str) -> String {
        let e = self.page.handle_command(PageCommand::EvalJs { id: 1, source: s.into() }, &mut self.measurer);
        self.collect(e).unwrap()
    }
    fn check(&mut self, s: &str) {
        assert_eq!(self.eval(s), "true", "{s}");
    }
    fn until(&mut self, s: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let e = self.page.poll(&mut self.measurer);
            self.collect(e);
            if self.eval(s) == "true" {
                break;
            }
            self.wake
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("waiting for {s}"));
        }
    }
    fn paths(&self) -> Vec<String> {
        self.mock.requests().into_iter().map(|r| r.url.path().to_string()).collect()
    }
    fn puts(&self) -> usize {
        self.ops.iter().filter(|op| matches!(op, ResourceOp::PutFont { .. })).count()
    }
}
fn route(mock: &mut MockTransport, url: &str, status: u16, body: Vec<u8>, headers: &[(&str, &str)]) {
    let mut res = RawHttpResponse::new(status, body);
    res.headers = headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    mock.insert("GET", &Url::parse_with_base(url, &Url::parse(BASE).unwrap()).unwrap(), res);
}
// A single head table suffices for runtime resource tests; glyph reconstruction is tested in net.
fn sfnt() -> Vec<u8> {
    let mut b = vec![0; 84];
    b[..12].copy_from_slice(&[0, 1, 0, 0, 0, 1, 0, 16, 0, 0, 0, 0]);
    b[12..16].copy_from_slice(b"head");
    b[23] = 28;
    b[27] = 54;
    b[46..48].copy_from_slice(&1000u16.to_be_bytes());
    b
}
fn woff(woff2: bool) -> Vec<u8> {
    let ttf = sfnt();
    let mut b = vec![0; if woff2 { 48 } else { 64 }];
    b[..4].copy_from_slice(if woff2 { b"wOF2" } else { b"wOFF" });
    b[4..8].copy_from_slice(&ttf[..4]);
    b[13] = 1;
    b[19] = 84;
    if woff2 {
        b[23] = 58;
        b.extend([1, 54, 0x50, 3, 0x10]);
        b.extend_from_slice(&ttf[28..82]);
        b.push(3);
    } else {
        b[44..48].copy_from_slice(b"head");
        b[51] = 64;
        b[55] = 54;
        b[59] = 54;
        b.extend_from_slice(&ttf[28..]);
    }
    let len = b.len() as u32;
    b[8..12].copy_from_slice(&len.to_be_bytes());
    b
}
fn array(bytes: &[u8]) -> String {
    format!("new Uint8Array({bytes:?})")
}
fn article(url: &str) -> String {
    format!("<style>@font-face{{font-family:Brand;src:url('{url}')}}body{{font-family:Brand}}</style><p>News</p>")
}

#[test]
fn m4b_p1_request_signal_gc_rooting_and_abort_timeout_reschedule() {
    let mut tab = Tab::with(Default::default(), Default::default(), None);
    tab.page.set_stress_gc(true);
    tab.load("<p>request</p>");
    tab.check(r#"var opts={method:'POST',get signal(){return AbortSignal.abort('ok')},get body(){let a=Array.from([1,2,3]);return 'hi'}};
        var r=new Request('/api',opts),reason=''; fetch('/api',opts).catch(e=>reason=e);
        r.signal.aborted && r.signal.reason==='ok' && r.headers instanceof Headers"#);
    tab.check("reason==='ok'");
    tab.eval("var calls=[]; AbortSignal.timeout(1).onabort=()=>{calls.push(1);AbortSignal.timeout(2).onabort=()=>calls.push(3)};AbortSignal.timeout(1).onabort=()=>calls.push(2)");
    for ms in [1, 2] {
        let e = tab.page.advance_time(Duration::from_millis(ms), true, &mut tab.measurer);
        tab.collect(e);
    }
    tab.check("calls.join()==='1,2,3'");
    assert_eq!(tab.page.stats().js_errors, 0);
}

#[test]
fn m4b_p1_intersection_observer_nonzero_threshold_and_percent_root_margin() {
    let mut t = Tab::new(Default::default(),"<style>*{margin:0}#gap{height:400px}#target{height:100px}</style><div id=gap></div><div id=target></div><div style='height:700px'></div>");
    t.eval(r#"var seen=[], bounds='', el=document.querySelector('#target');
        new IntersectionObserver(es=>seen.push(es[0].intersectionRatio),{threshold:0.5}).observe(el);
        new IntersectionObserver(es=>bounds=[es[0].rootBounds.top,es[0].rootBounds.bottom].join(),{rootMargin:'50% 0px'}).observe(el)"#);
    t.check("seen.length===1 && bounds==='-200,600'");
    for (pos, n) in [(10, 1), (55, 2), (10, 3), (0, 3)] {
        t.eval(&format!("window.scrollTo(0,{pos})"));
        assert_eq!(t.eval("seen.length"), n.to_string());
    }
}

#[test]
fn font_face_on_demand_http_woff1_and_woff2_fetch() {
    for version2 in [false, true] {
        let mut mock = MockTransport::default();
        route(&mut mock, "https://cdn.test/face", 200, woff(version2), &[("Access-Control-Allow-Origin", "*")]);
        let mut t = Tab::new(
            mock,
            &format!(
                "<style>@font-face{{font-family:Unused;src:url(/unused)}}</style>{}",
                article("https://cdn.test/face")
            ),
        );
        t.idle();
        assert_eq!(t.paths(), ["/face"]);
        assert!(t.mock.requests()[0]
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("origin") && v == "https://page.test"));
        assert_eq!(t.page.stats().fonts_loaded, 1);
        assert!(t.ops.iter().any(|op| matches!(op,ResourceOp::PutFont {family,sfnt_bytes,..} if family=="Brand" && decode_webfont(sfnt_bytes,&FontLimits::default()).is_ok())));
    }
}

#[test]
fn font_face_data_url_blob_url_and_stylesheet_relative_url() {
    let b = String::from_utf8(makepad_base64::base64_encode(&woff(false), &makepad_base64::BASE64_STANDARD)).unwrap();
    let mut mock = MockTransport::default();
    route(
        &mut mock,
        "https://cdn.test/css/app.css",
        200,
        b"@font-face{font-family:Remote;src:url(../fonts/face.ttf)}.r{font-family:Remote}".to_vec(),
        &[("Content-Type", "text/css")],
    );
    route(&mut mock, "https://cdn.test/fonts/face.ttf", 200, sfnt(), &[("Access-Control-Allow-Origin", "*")]);
    let mut t = Tab::new(
        mock,
        &format!(
            "<link rel=stylesheet href='https://cdn.test/css/app.css'>{}<p class=r>remote</p>",
            article(&format!("data:font/woff;base64,{b}"))
        ),
    );
    t.idle();
    assert_eq!(t.puts(), 2);
    assert_eq!(t.paths(), ["/css/app.css", "/fonts/face.ttf"]);
    t.eval(&format!("var url=URL.createObjectURL(new Blob([{}]));var face=new FontFace('BlobFace','url('+url+')');document.fonts.add(face);face.load()",array(&sfnt())));
    t.until("face.status==='loaded'");
    assert_eq!(t.puts(), 3);
}

#[test]
fn font_face_src_format_filter_and_fallback_cascade() {
    let mut mock = MockTransport::default();
    route(&mut mock, "/missing", 404, vec![], &[]);
    route(&mut mock, "/good", 200, woff(false), &[]);
    let mut t = Tab::new(mock,"<style>@font-face{font-family:Brand;src:url(/bad.svg) format(svg), url(/missing) format(woff2),url(/good) format(woff)}body{font-family:Brand}</style>hello");
    t.idle();
    assert_eq!(t.paths(), ["/missing", "/good"]);
    assert_eq!(t.puts(), 1);
    t.eval("var f=new FontFace('Other','url(/good)');document.fonts.add(f);f.load()");
    t.check("f.status==='loaded'");
    assert_eq!(t.paths(), ["/missing", "/good"]);
}

/// The weights of one variable font name the same file, as font services serve them: the faces
/// share one fetch, and a failed one sends them all on to their next source together.
#[test]
fn font_faces_naming_one_file_fetch_it_once() {
    let mut mock = MockTransport::default();
    route(&mut mock, "/missing", 404, vec![], &[]);
    route(&mut mock, "/var.woff2", 200, woff(true), &[]);
    let face = |weight| format!("@font-face{{font-family:Brand;font-weight:{weight};src:url(/missing),url(/var.woff2) format('woff2')}}");
    let mut t = Tab::new(mock, &format!("<style>{}{}{}p{{font-family:Brand}}b{{font-family:Brand;font-weight:500}}i{{font-family:Brand;font-weight:700}}</style><p>one</p><b>two</b><i>three</i>", face(400), face(500), face(700)));
    t.idle();
    assert_eq!(t.paths(), ["/missing", "/var.woff2"]);
    assert_eq!((t.page.stats().fonts_loaded, t.puts()), (3, 3));
    t.check("Array.from(document.fonts).every(f=>f.status==='loaded')");
}

#[test]
fn font_face_cors_rejection_and_unicode_range_filtering() {
    let mut mock = MockTransport::default();
    route(&mut mock, "https://cdn.test/denied", 200, sfnt(), &[]);
    route(&mut mock, "/latin", 200, sfnt(), &[]);
    let mut t = Tab::new(mock,"<style>@font-face{font-family:Denied;src:url(https://cdn.test/denied)}@font-face{font-family:Latin;src:url(/latin);unicode-range:U+00E0-00FF}p{font-family:Latin}b{font-family:Denied}</style><p>abc</p><b>x</b>");
    t.idle();
    assert_eq!(t.paths(), ["/denied"]);
    assert_eq!(t.puts(), 0);
    t.check("Array.from(document.fonts).find(f=>f.family==='Denied').status==='error'");
    t.eval("document.querySelector('p').textContent='é'");
    t.until("document.fonts.check('16px Latin','é')");
    assert_eq!(t.puts(), 1);
}

#[test]
fn font_face_descriptors_read_as_specified_and_setters_validate_and_republish() {
    let mut mock = MockTransport::default();
    route(&mut mock, "/f.ttf", 200, sfnt(), &[]);
    let mut t = Tab::new(mock, "<style>@font-face{font-family:Ranged;src:url(/f.ttf);font-weight:900 100;font-style:oblique 90deg -90deg;font-stretch:200% 50%}@font-face{font-family:Plain;src:url(/f.ttf);font-style:normal 10deg}</style><p>text</p>");
    t.eval("var faces=Array.from(document.fonts),r=faces[0]");
    t.check("r.weight==='900 100' && r.style==='oblique 90deg -90deg' && r.stretch==='200% 50%'");
    t.check("faces[1].weight==='normal' && faces[1].style==='normal'");
    t.eval(&format!("var f=new FontFace('Set',{}),err='';document.fonts.add(f)", array(&sfnt())));
    assert_eq!(t.puts(), 1);
    t.eval("f.weight='BOLD';f.style='oblique 0deg';f.stretch='calc(0% - 10%)'");
    t.check("f.weight==='bold' && f.style==='normal' && f.stretch==='calc(-10%)'");
    assert!(t.ops.iter().any(|op| matches!(op, ResourceOp::PutFont { weight_min: 700, weight_max: 700, .. })));
    t.eval("try{f.weight='1001'}catch(e){err=e.name}");
    t.check("err==='SyntaxError' && f.weight==='bold'");
}

#[test]
fn js_font_face_constructor_buffer_and_url_load() {
    let mut mock = MockTransport::default();
    route(&mut mock, "/f.woff", 200, woff(false), &[]);
    let mut t = Tab::new(mock, "<p>fonts</p>");
    t.check(&format!(
        "var f=new FontFace('Buf',{}), ok=false; f.loaded.then(x=>ok=x===f);f.status==='loaded'",
        array(&sfnt())
    ));
    t.check("ok");
    t.eval("var bad=new FontFace('Invalid',new Uint8Array([0])),err='';bad.loaded.catch(e=>err=e.name)");
    t.check("bad.status==='error' && err==='SyntaxError'");
    t.eval("var n=new FontFace('Net','url(/f.woff)',{style:'italic',weight:'700'}),done=false;n.load().then(x=>done=x===n)");
    t.until("done");
    t.check("n.style==='italic' && n.weight==='700' && n.status==='loaded'");
    assert_eq!(t.puts(), 0);
}

#[test]
fn document_fonts_set_crud_iterators_check_load_and_ready() {
    let mut mock = MockTransport::default();
    route(&mut mock, "/ok", 200, sfnt(), &[]);
    let mut t = Tab::new(
        mock,
        "<style>@font-face{font-family:CSS;src:url(/unused)}</style><script>var initial=document.fonts.size</script>",
    );
    t.check("initial===1 && document.fonts instanceof EventTarget");
    t.check(r#"var s=document.fonts,f=new FontFace('MyFont','url(/ok)',{weight:'bold'}),ev=[];
        s.addEventListener('loading',e=>ev.push(e.type));s.onloadingdone=e=>ev.push(e.type);s.onloadingerror=e=>ev.push(e.type);
        s.add(f)===s && s.has(f) && s.size===2 && !s.check('16px MyFont') && s.status==='loaded'"#);
    t.check(
        r#"var keys=Array.from(s.keys()), values=Array.from(s), pairs=Array.from(s.entries()), calls=[];
        s.forEach(function(a,b,c){calls.push(a===b && c===s && this===f)},f);
        keys[1]===f && values[1]===f && pairs[1][0]===f && pairs[1][1]===f && calls.join()==='true,true'"#,
    );
    t.check("var list,ready=false,old=s.ready; s.load('bold 16px MyFont').then(v=>list=v);f.loaded.then(()=>ev.push('loaded'));s.ready.then(v=>ready=v===s);old!==s.ready && s.status==='loading'");
    t.until("ready && list.length===1 && list[0]===f");
    t.check("s.check('16px MyFont') && ev.join()==='loading,loaded,loadingdone'");
    t.eval("var failed=false,bad=new FontFace('Bad','url(/absent)');s.add(bad);s.load('16px Bad').catch(e=>failed=e.name==='NetworkError')");
    t.until("failed");
    t.check("ev.includes('loadingerror') && s.delete(f) && !s.has(f)");
    t.check("s.clear();s.size===1 && !s.delete(Array.from(s)[0])");
}

#[test]
fn font_load_triggers_layout_reflow_width_change() {
    let (release, gate) = mpsc::channel();
    let mut mock = MockTransport::default();
    route(&mut mock, "/held", 200, sfnt(), &[]);
    let mut t = Tab::with(Default::default(), mock, Some(gate));
    t.load("<style>@font-face{font-family:WideWebFont;src:url(/held)}#s{display:inline-block;font-size:20px;font-family:WideWebFont}</style><span id=s>ABCD</span>");
    let width = "document.querySelector('#s').getBoundingClientRect().width";
    assert_eq!(t.eval(width), "48");
    release.send(()).unwrap();
    t.idle();
    t.measurer.wide = t.ops.iter().find_map(|op| match op {
        ResourceOp::PutFont { handle, .. } => Some(*handle),
        _ => None,
    });
    assert!(t.measurer.wide.is_some());
    t.page.invalidate_fonts();
    let e = t.page.poll(&mut t.measurer);
    t.collect(e);
    assert_eq!(t.eval(width), "160");
}

#[test]
fn navigation_and_delete_emit_remove_font_and_clear() {
    let (release, gate) = mpsc::channel();
    let mut mock = MockTransport::default();
    route(&mut mock, "/held", 200, sfnt(), &[]);
    let mut t = Tab::with(Default::default(), mock, Some(gate));
    t.load("<style>@font-face{font-family:CSS;src:url(/idle)}</style>");
    t.eval(&format!("var s=document.fonts, f=new FontFace('JS',{});s.add(f)", array(&sfnt())));
    let handle = t
        .ops
        .iter()
        .find_map(|o| if let ResourceOp::PutFont { handle, .. } = o { Some(*handle) } else { None })
        .unwrap();
    t.check("s.delete(f) && s.size===1");
    assert!(t.ops.contains(&ResourceOp::RemoveFont { handle }));
    t.check("s.add(f);s.clear();s.size===1 && Array.from(s)[0].family==='CSS'");
    t.eval("var late=new FontFace('Late','url(/held)');s.add(late);late.load().catch(()=>{})");
    t.ops.clear();
    t.load("<p>next document</p>");
    release.send(()).unwrap();
    t.idle();
    t.check("document.fonts.size===0");
    assert!(t.ops.contains(&ResourceOp::Clear));
    assert_eq!(t.puts(), 0);
}

#[test]
fn adversarial_font_dos_caps_and_stress_gc() {
    let mut mock = MockTransport::default();
    route(&mut mock, "/ok", 200, sfnt(), &[]);
    let mut t =
        Tab::with(RuntimeConfig { max_font_bytes: 1024, max_fonts_per_document: 2, ..Default::default() }, mock, None);
    t.page.set_stress_gc(true);
    t.load("<p>limits</p>");
    t.check("var big=new FontFace('Big',new Uint8Array(1025)),error='';big.loaded.catch(e=>error=e.name);big.status==='error'");
    t.check("error==='SyntaxError'");
    t.eval(
        r#"var ok=false,ready=false,limit='';(()=>{
        let f=new FontFace('Pending','url(/ok)');document.fonts.add(f);f.load().then(v=>ok=v.status==='loaded');
        document.fonts.ready.then(()=>ready=true);try{new FontFace('Extra','url(/x)')}catch(e){limit=e.name}
        document.fonts.delete(f)})()"#,
    );
    t.page.collect_garbage();
    t.until("ok && ready");
    t.check("limit==='QuotaExceededError'");
    assert_eq!(t.page.stats().js_errors, 0);
    for config in [
        RuntimeConfig { max_subresources: 0, ..Default::default() },
        RuntimeConfig { max_inflight_fetches: 0, ..Default::default() },
    ] {
        let mut blocked = Tab::with(config, MockTransport::default(), None);
        blocked.load("<p>fixture</p>");
        blocked.eval(
            r#"var f=new FontFace('Limited','url(/a),url(/b)'),failed=false,ready=false;
            document.fonts.add(f);f.load().catch(e=>failed=e.name==='NetworkError');
            document.fonts.ready.then(()=>ready=true)"#,
        );
        blocked.until("failed && ready");
        assert_eq!(blocked.puts(), 0);
    }
}

#[test]
fn integrated_webfont_article_smoke() {
    let real = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../widgets/resources/IBMPlexSans-Text.ttf"),
    )
    .unwrap();
    let mut mock = MockTransport::default();
    route(&mut mock, "/latin", 200, real, &[]);
    let html = format!(
        r#"<style>
        @media(min-width:700px) {{ @supports(display:block) {{
            @font-face {{ font-family:Article; src:url(/latin); unicode-range:U+0000-00FF }}
        }} }}
        @font-face {{ font-family:Article; src:url(/other); unicode-range:U+4?? }}
        article {{ font-family:Article }}
        </style><article>Daily News</article>
        <script>var ready=false;document.fonts.add(new FontFace('Buffer',{}));
        document.fonts.ready.then(()=>ready=true)</script>"#,
        array(&sfnt())
    );
    let mut t = Tab::new(mock, &html);
    t.idle();
    t.check("ready && document.fonts.size===3");
    assert_eq!(t.paths(), ["/latin"]);
    assert_eq!(t.puts(), 2);
    assert!(t.page.display_list().unwrap().text_runs().any(|run| run.text.contains("News") && run.font.families.iter().any(|f| &**f=="Article")));
}

#[test]
fn css_face_set_keeps_lazy_rules_and_uses_local_sources_in_order() {
    let rules = (0..96).map(|i| format!("@font-face{{font-family:Face{i};src:url(/{i})}}")).collect::<String>();
    let mut mock = MockTransport::default();
    route(&mut mock, "/95", 200, sfnt(), &[]);
    let mut tab = Tab::new(mock, &format!("<style>{rules}p{{font-family:Face95}}</style><p>X</p>"));
    tab.idle();
    tab.check("document.fonts.size===96 && Array.from(document.fonts)[95].status==='loaded'");
    assert_eq!(tab.paths(), ["/95"]);
    tab.page.register_local_font(&["Test Regular", "Test-Regular"], &sfnt()).unwrap();
    tab.eval("var f=new FontFace('Alias','local(Missing), local(test-Regular), url(/unused)');document.fonts.add(f);f.load()");
    tab.check("f.status==='loaded'");
    assert_eq!(tab.puts(), 2);
    assert_eq!(tab.paths(), ["/95"]);
    tab.load("<p>different document</p>");
    tab.eval("var f=new FontFace('Alias','local(Test-Regular)');document.fonts.add(f);f.load().catch(()=>{})");
    tab.check("f.status==='error'");
}

#[test]
fn font_display_limits_swapping_without_failing_the_load() {
    for (mode, delay, swaps) in [("optional", 150, false), ("fallback", 3200, false),
        ("fallback", 200, true), ("block", 3500, true), ("swap", 3500, true)] {
        let (release, gate) = mpsc::channel();
        let mut mock = MockTransport::default();
        route(&mut mock, "/held", 200, sfnt(), &[]);
        let mut tab = Tab::with(Default::default(), mock, Some(gate));
        tab.load(&format!("<style>@font-face{{font-family:Wait;src:url(/held);font-display:{mode}}}p{{font-family:Wait}}</style><p>X</p>"));
        let events = tab.page.advance_time(Duration::from_millis(delay), false, &mut tab.measurer);
        tab.collect(events);
        release.send(()).unwrap();
        tab.idle();
        tab.check("Array.from(document.fonts)[0].status==='loaded'");
        assert_eq!(tab.puts(), usize::from(swaps), "{mode} after {delay}ms");
    }
}
