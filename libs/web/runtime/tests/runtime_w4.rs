#![forbid(unsafe_code)]

use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{DisplayItem, FixedTextMeasurer, PageCommand, PageEvent, Size};

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { id: 1, ok, value }) => {
            assert!(ok, "evaluating {source}: {value}");
            Some(value)
        }
        _ => None,
    }).expect("script result")
}

#[test]
fn unchanged_container_results_need_no_second_layout() {
    let html = "<!doctype html><style>
        #panel { container-type:inline-size; width:140px }
        #item { height:16px }
        @container (width > 160px) { #item { height:24px } }
        @container (width > 200px) { #item::before { content:'wide' } }
        </style><div id=panel><div id=item></div></div>";
    let mut page = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    page.handle_command(PageCommand::LoadHtml { base_url: "about:blank".into(), html: html.into() }, &mut FixedTextMeasurer);
    assert_eq!(page.last_layout_passes(), 1);
    assert_eq!(eval(&mut page, "panel.style.width='150px';item.offsetHeight"), "16");
    assert_eq!(page.last_layout_passes(), 1);
    assert_eq!(eval(&mut page, "panel.style.width='190px';item.offsetHeight"), "24");
    assert_eq!(page.last_layout_passes(), 2);
    assert_eq!(eval(&mut page, "panel.style.width='220px';item.offsetHeight"), "24");
    assert!(page.display_list().unwrap().text_runs().any(|run| run.text == "wide"));
    assert_eq!(eval(&mut page, "panel.style.width='120px';item.offsetHeight"), "16");
    assert_eq!(eval(&mut page, "panel.style.width='130px';item.offsetHeight"), "16");
    assert_eq!(page.last_layout_passes(), 1);
    assert_eq!(eval(&mut page, "var a=item.animate({width:['20cqw','40cqw']},10000);
        a.pause();a.currentTime=5000;item.offsetWidth"), "39");
}

#[test]
fn nested_container_flush_and_generated_counter_order() {
    let html = r#"<!doctype html><style>
        #outer { container: outer / inline-size; width: 120px }
        #inner { container-type: inline-size; width: 30px }
        @container outer (min-width: 100px) { #inner { width: 80px } }
        #subject { color: red; counter-increment: n }
        @container (min-width: 60px) { #subject { color: green } }
        body { counter-reset: n }
        #subject::before { content: 'B' counter(n) }
        #child { counter-increment: n 2 }
        #child::before { content: 'C' counter(n) }
        #hidden { display: none; counter-increment: n 10 }
        #subject::after { content: 'A' counter(n) }
        #added { container-type: inline-size; width: 90px }
        #added b { opacity: 0; transition: opacity 1s linear }
        @container (min-width: 60px) { #added b { opacity: 1 } }
    </style><div id=outer><div id=inner><div id=subject><span id=child></span><i id=hidden></i></div></div></div>"#;
    let mut page = PageSession::new(Size::new(240.0, 100.0), RuntimeConfig::default());
    page.handle_command(PageCommand::LoadHtml { base_url: "about:blank".into(), html: html.into() }, &mut FixedTextMeasurer);
    assert_eq!(page.last_layout_passes(), 3, "the outer size, inner size, then descendant style converge");
    let painted: String = page.display_list().expect("initial frame").text_runs().map(|run| run.text).collect();
    assert!(painted.starts_with("B1"), "::before reads its element's increment: {painted}");
    assert!(painted.contains("C3"), "the child increments the enclosing counter: {painted}");
    assert!(painted.ends_with("A3"), "::after sees the child's increment and skips the hidden increment: {painted}");

    let source = r#"var subject = document.getElementById('subject');
        var before = getComputedStyle(subject).color;
        document.getElementById('outer').style.width = '40px';
        before + ' -> ' + getComputedStyle(subject).color"#;
    assert_eq!(eval(&mut page, source), "rgb(0, 128, 0) -> rgb(255, 0, 0)",
        "getComputedStyle resolves the nested queries immediately after resizing the outer container");

    page.advance_time(std::time::Duration::ZERO, true, &mut FixedTextMeasurer);
    let inserted = r#"var added = document.createElement('div'), target = document.createElement('b');
        added.id = 'added'; added.appendChild(target); document.body.appendChild(added);
        getComputedStyle(target).opacity"#;
    assert_eq!(eval(&mut page, inserted), "1", "the inserted target starts at its container-query opacity");
    assert!(!page.has_active_animations(), "intermediate styles must not start a transition");
    let change = "target.style.opacity='0'; added.style.width='80px'; getComputedStyle(target).opacity";
    assert_eq!(eval(&mut page, change), "1", "the size pass preserves the ordinary transition's sampled opacity");
    assert!(page.has_active_animations(), "a subsequent author style change starts its transition");
}

#[test]
fn intersection_observer_clips_per_axis() {
    let html = r#"<style>* { margin: 0 }
        #clip { position: relative; width: 20px; height: 20px; overflow-x: clip; overflow-y: visible }
        #clip div { position: absolute; width: 10px; height: 10px }
        #vertical { top: 30px; left: 0 } #horizontal { left: 15px; top: 0 }
    </style><div id=clip><div id=vertical></div><div id=horizontal></div></div>"#;
    let mut page = PageSession::new(Size::new(100., 100.), RuntimeConfig::default());
    page.handle_command(PageCommand::LoadHtml { base_url: "about:blank".into(), html: html.into() }, &mut FixedTextMeasurer);
    eval(&mut page, r#"var seen = {}, observer = new IntersectionObserver(entries => {
        for (const e of entries) seen[e.target.id] = [e.isIntersecting, e.intersectionRatio].join();
    }); observer.observe(document.getElementById('vertical')); observer.observe(document.getElementById('horizontal'))"#);
    assert_eq!(eval(&mut page, "seen.vertical"), "true,1", "vertical overflow remains fully visible");
    assert_eq!(eval(&mut page, "seen.horizontal"), "true,0.5", "horizontal overflow is clipped");
}

#[test]
fn background_and_img_share_a_fetched_picture() {
    use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
    use makepad_web_runtime::ResourceOp;
    use makepad_web_types::PictureRef;
    use std::{sync::Arc, time::Duration};

    struct Transport(Arc<MockTransport>);
    impl NetTransport for Transport {
        fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
            self.0.round_trip(req, limits)
        }
    }

    let mut mock = MockTransport::default();
    let mut route = |path, mime: &str, body: &[u8]| {
        let mut response = RawHttpResponse::new(200, body.to_vec());
        response.headers.push(("content-type".into(), mime.into()));
        mock.insert("GET", &Url::parse(&format!("https://example.org/{path}")).unwrap(), response);
    };
    let png = [
        137,80,78,71,13,10,26,10,0,0,0,13,73,72,68,82,0,0,0,4,0,0,0,4,8,6,0,0,0,169,241,158,126,
        0,0,0,18,73,68,65,84,120,218,99,248,207,192,240,31,25,51,144,46,0,0,60,64,31,225,26,
        243,165,72,0,0,0,0,73,69,78,68,174,66,96,130,
    ];
    route("assets/style.css", "text/css", b"p { background: url(dot.png); mask: url(dot.png) } p::before { content:'a'; background: url('icon.svg') }");
    route("assets/dot.png", "image/png", &png);
    route("assets/icon.svg", "image/svg+xml", br#"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="3"/>"#);
    let mock = Arc::new(mock);
    let mut page = PageSession::with_transport(Size::new(120., 96.), RuntimeConfig::default(), Transport(mock.clone()));
    let html = "<link rel=stylesheet href='/assets/style.css'><img src='/assets/dot.png'><p>x</p>";
    let mut events = page.handle_command(PageCommand::LoadHtml {
        base_url: "https://example.org/doc/".into(), html: html.into(),
    }, &mut FixedTextMeasurer);
    events.extend(page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2)));
    let mut paths: Vec<_> = mock.requests().iter().map(|r| r.url.path().to_owned()).collect();
    paths.sort();
    assert_eq!(paths, ["/assets/dot.png", "/assets/icon.svg", "/assets/style.css"], "one fetch per resolved URL");
    let handle = events.iter().find_map(|e| match e {
        RuntimeEvent::Resource(ResourceOp::PutImageRgba { handle, .. } | ResourceOp::PutImageEncoded { handle, .. }) => Some(*handle),
        _ => None,
    }).expect("decoded raster image");
    let items = &page.display_list().unwrap().items;
    assert!(items.iter().any(|i| matches!(i, DisplayItem::DrawImage { image, .. } if *image == handle)));
    assert!(items.iter().any(|i| matches!(i, DisplayItem::FillImage(f) if f.picture == PictureRef::Image(handle)
        && f.tile.width == 4.0 && f.tile.height == 4.0)), "background shares the image handle");
    assert!(items.iter().any(|i| matches!(i, DisplayItem::FillImage(f) if matches!(f.picture, PictureRef::Svg(_))
        && f.tile.width == 2.0 && f.tile.height == 3.0)), "pseudo-element fetches its own background");
    let source = items.iter().position(|i| matches!(i, DisplayItem::MaskSource { luminance: false })).expect("the mask of the paragraph");
    assert!(matches!(&items[source + 1], DisplayItem::FillImage(f) if f.picture == PictureRef::Image(handle)),
        "the mask is rebased against its sheet and shares the fetched image");
}

#[test]
fn css_register_property_errors() {
    let html = r#"<!doctype html><style>@property --sheet { syntax: '<length>'; inherits: false; initial-value: 1px }</style>
        <div id=outer style="--len: 40px; --sheet: 9px"><div id=inner></div></div>"#;
    let mut page = PageSession::new(Size::new(240.0, 100.0), RuntimeConfig::default());
    page.handle_command(PageCommand::LoadHtml { base_url: "about:blank".into(), html: html.into() }, &mut FixedTextMeasurer);
    let name = |source: &str| eval(&mut PageSession::new(Size::new(10.0, 10.0), RuntimeConfig::default()),
        &format!("try {{ {source}; 'ok' }} catch (e) {{ (e instanceof DOMException) + ':' + e.name }}"));
    // Properties and Values API 1 §2.1, in the order of the algorithm.
    assert_eq!(name("CSS.registerProperty({name: 'len', inherits: false})"), "true:SyntaxError");
    assert_eq!(name("CSS.registerProperty({name: '--a', syntax: '<bogus>', inherits: false, initialValue: '0'})"), "true:SyntaxError");
    // An omitted initial value is the guaranteed-invalid value, whatever the syntax.
    assert_eq!(name("CSS.registerProperty({name: '--a', syntax: '<length>', inherits: false})"), "ok");
    assert_eq!(name("CSS.registerProperty({name: '--a', syntax: '<length>', inherits: false, initialValue: '2em'})"), "true:SyntaxError");
    assert_eq!(name("CSS.registerProperty({name: '--a', syntax: '<length>', inherits: false, initialValue: 'red'})"), "true:SyntaxError");
    // `inherits` defaults to true (checked on the page below).
    assert_eq!(name("CSS.registerProperty({name: '--a', syntax: '<length>', initialValue: '0px'})"), "ok");
    assert_eq!(name("CSS.registerProperty({name: '--a', inherits: true})"), "ok");
    assert_eq!(name("CSS.registerProperty({name: '--a', inherits: true}); CSS.registerProperty({name: '--a', inherits: true})"),
        "true:InvalidModificationError");
    let inner = "getComputedStyle(document.getElementById('inner')).getPropertyValue";
    assert_eq!(eval(&mut page, &format!("{inner}('--len') + '|' + {inner}('--sheet')")), "40px|1px");
    let inherited = format!("CSS.registerProperty({{name: '--inh', syntax: '<length>', initialValue: '0px'}});
        document.getElementById('outer').style.setProperty('--inh', '5px'); {inner}('--inh')");
    assert_eq!(eval(&mut page, &inherited), "5px", "a registration without `inherits` inherits");
    let register = "CSS.registerProperty({name: '--len', syntax: '<length>', inherits: false, initialValue: '3px'});
        CSS.registerProperty({name: '--sheet', syntax: '<length>', inherits: true, initialValue: '2px'});";
    assert_eq!(eval(&mut page, &format!("{register} {inner}('--len') + '|' + {inner}('--sheet')")), "3px|9px",
        "a registration applies at once and wins over the @property rule of its name");
    let restyle = "document.head.appendChild(document.createElement('style')).textContent = 'i { color: red }';";
    assert_eq!(eval(&mut page, &format!("{restyle} {inner}('--len') + '|' + {inner}('--sheet')")), "3px|9px",
        "registrations outlive a rebuild of the sheets");
}

#[test]
fn author_styled_button_drops_the_native_face() {
    use makepad_web_types::{Color, FormControlKind};
    let html = r#"<!doctype html><style>
        #styled { background: rgb(0, 128, 0); color: rgb(255, 0, 0) } input { accent-color: rgb(0, 0, 255) }
        </style><button>pla<style>.invisible {display:none}</style><span class=invisible>hidden</span><script>void 0</script><template>hidden</template>in</button><button id=styled>styled</button><button style="border-top-width: 3px">edged</button>
        <input type=checkbox checked><input type=checkbox style="appearance: none"><input style="-webkit-appearance: none" value=bare>"#;
    let mut page = PageSession::new(Size::new(400.0, 100.0), RuntimeConfig::default());
    page.handle_command(PageCommand::LoadHtml { base_url: "about:blank".into(), html: html.into() }, &mut FixedTextMeasurer);
    let controls: Vec<_> = page.display_list().expect("frame").items.iter().filter_map(|item| match item {
        DisplayItem::FormControl(c) => {
            let name = match &c.kind {
                FormControlKind::Button { label, .. } => label.clone(),
                FormControlKind::TextInput { value, .. } => value.clone(),
                other => format!("{other:?}"),
            };
            Some((name, c.face, c.accent, c.ink))
        }
        _ => None,
    }).collect();
    let (black, blue) = (Color::BLACK, Some(Color::rgb(0, 0, 255)));
    assert_eq!(controls, [
        ("plain".to_string(), true, None, black),
        ("styled".to_string(), false, None, Color::rgb(255, 0, 0)),
        ("edged".to_string(), false, None, black),
        ("Checkbox { checked: true }".to_string(), true, blue, black),
        ("bare".to_string(), false, blue, black),
    ], "the user agent's own border keeps the face; an author background or border, or `appearance: none`, takes it off; \
        the unstyled checkbox with `appearance: none` leaves no control item");
}
