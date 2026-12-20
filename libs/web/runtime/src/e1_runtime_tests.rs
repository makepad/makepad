#![forbid(unsafe_code)]

use super::{parse_abs_svg_len, SvgIntrinsic, SvgNatural};
use crate::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

fn load(html: &str, config: RuntimeConfig, transport: MockTransport) -> PageSession {
    let mut page = PageSession::with_transport(Size::new(400., 300.), config, transport);
    page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    page
}

fn js(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    let (ok, value) = events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => Some((ok, value)),
        _ => None,
    }).expect("script evaluation result");
    assert!(ok, "{source}: {value}");
    value
}

fn frame(page: &mut PageSession) {
    page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
}

#[test]
fn svg_natural_matrix_matches_svg2_and_zero_rules() {
    let one = Some((1., 1.));
    let two = Some((1000., 500.));
    for (w, h, vb, width, height, ratio, legacy) in [
        ("50", "25", Some((1000., 1000.)), Some(50.), Some(25.), Some(2.), (50., 25.)),
        ("", "25", two, None, Some(25.), Some(2.), (50., 25.)),
        ("50", "", two, Some(50.), None, Some(2.), (50., 25.)),
        ("", "25", None, None, Some(25.), None, (300., 25.)),
        ("50", "", None, Some(50.), None, None, (50., 150.)),
        ("", "", two, None, None, Some(2.), (0., 0.)),
        ("", "", None, None, None, None, (300., 150.)),
        ("100", "0", one, Some(100.), Some(100.), Some(1.), (100., 100.)),
        ("100", "0", None, Some(100.), Some(0.), None, (100., 0.)),
        ("0", "100", one, Some(0.), Some(100.), Some(1.), (0., 100.)),
        ("0", "100", None, Some(0.), Some(100.), None, (0., 100.)),
        ("0", "0", one, Some(0.), Some(0.), Some(1.), (0., 0.)),
        ("100", "0", two, Some(100.), Some(50.), Some(2.), (100., 50.)),
        ("50%", "", None, None, None, None, (300., 150.)),
    ] {
        let natural = SvgIntrinsic::from_parts(parse_abs_svg_len(w), parse_abs_svg_len(h), vb).natural();
        assert_eq!(natural, SvgNatural { width, height, ratio }, "w={w} h={h} vb={vb:?}");
        assert_eq!(natural.legacy_size(Size::ZERO), Size::new(legacy.0, legacy.1), "w={w} h={h} vb={vb:?}");
    }
}

#[test]
fn empty_and_zero_size_svg_documents_load() {
    use crate::fetch_worker::measure_svg_with_intrinsic;
    for (attrs, expected) in [("", (300., 150.)), ("width='100' height='0'", (100., 0.)),
        ("width='0' height='100' viewBox='0 0 1 1'", (0., 100.))] {
        let (w, h, intr) = measure_svg_with_intrinsic(&format!("<svg xmlns='http://www.w3.org/2000/svg' {attrs}/>")).unwrap();
        assert_eq!((w, h), expected, "{attrs}");
        if attrs.is_empty() {
            assert_eq!(intr.natural(), SvgNatural::default());
            assert!(!intr.has_viewbox);
        }
    }
    assert!(measure_svg_with_intrinsic("<html></html>").is_err());
}

#[test]
fn object_svg_with_complete_natural_size_is_not_rewritten() {
    let mut html = "<!doctype html><style>img,object{display:block}</style>".to_owned();
    for tag in ["img", "object"] {
        let attr = if tag == "img" { "src" } else { "data" };
        for (i, style) in ["", "aspect-ratio:1/1"].iter().enumerate() {
            html.push_str(&format!("<{tag} id='{tag}{i}' style='{style}' {attr}=\"data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20width='100'%20height='0'/%3E\"></{tag}>"));
        }
    }
    html.push_str("<object id='partial' style='width:200px' data=\"data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20width='50'/%3E\"></object>");
    let mut page = load(&html, RuntimeConfig::default(), MockTransport::default());
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
    for (id, expected) in [("img0", "100,0"), ("img1", "100,100"), ("object0", "100,0"), ("object1", "100,100"), ("partial", "200,150")] {
        assert_eq!(js(&mut page, &format!("(r=>[r.width,r.height].join(','))(document.getElementById('{id}').getBoundingClientRect())")), expected, "{id}");
    }
}

#[test]
fn svg_srcset_density_scales_natural_dimensions() {
    let url = Url::parse("https://example.test/rect.svg").unwrap();
    let mut transport = MockTransport::default();
    let mut svg = RawHttpResponse::new(200, b"<svg xmlns='http://www.w3.org/2000/svg' width='90' height='30'/>".to_vec());
    svg.headers.push(("Content-Type".into(), "image/svg+xml".into()));
    transport.insert("GET", &url, svg);
    let mut page = load("<!doctype html><img id='single' src='rect.svg'><img id='double' srcset='rect.svg 2x'>",
        RuntimeConfig::default(), transport);
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
    assert_eq!(js(&mut page, "function size(img) { const r = img.getBoundingClientRect(); return [r.width,r.height].join(','); } \
        [size(single),size(double)].join('|')"), "90,30|45,15", "density scales both natural dimensions");
    assert_eq!(js(&mut page, "double.style.width='60px'; size(double)"), "60,20", "density preserves the SVG ratio");
}

#[test]
fn svg_zero_natural_sizes_img_and_object() {
    let rows = [
        ("100-height-0-viewBox-1-1", "width='100' height='0' viewBox='0 0 1 1'", "100,100"),
        ("100-height-0", "width='100' height='0'", "100,0"),
        ("0-height-100-viewBox-1-1", "width='0' height='100' viewBox='0 0 1 1'", "0,100"),
        ("0-height-100", "width='0' height='100'", "0,100"),
        ("0-height-0-viewBox-1-1", "width='0' height='0' viewBox='0 0 1 1'", "0,0"),
        ("100-height-0-viewBox-2-1", "width='100' height='0' viewBox='0 0 2 1'", "100,100"),
    ];
    let mut transport = MockTransport::default();
    for (name, attrs, _) in rows {
        let url = Url::parse(&format!("https://example.test/support/svg-width-{name}.svg")).unwrap();
        let body = format!("<svg xmlns='http://www.w3.org/2000/svg' {attrs}></svg>");
        let mut response = RawHttpResponse::new(200, body.into_bytes());
        response.headers.push(("Content-Type".into(), "image/svg+xml".into()));
        transport.insert("GET", &url, response);
    }
    let html = r#"<!doctype html><style>img,object{display:block}</style><div id="container"></div>
        <script>
        var trace = [], sizes = [];
        function probe(tag, file, style) {
            const element = document.createElement(tag);
            if (style) element.setAttribute('style', style);
            const url = 'support/svg-width-' + file + '.svg';
            if (tag === 'img') element.src = url;
            else element.data = url;
            const key = tag + '/' + file + '/' + style;
            const loaded = new Promise(resolve => {
                for (const type of ['load','error']) element.addEventListener(type, () => {
                    trace.push(key + '=' + type);
                    resolve();
                }, {once:true});
            });
            document.getElementById('container').append(element);
            loaded.then(() => requestAnimationFrame(() => {
                const r = element.getBoundingClientRect();
                sizes.push(key + '=' + [r.width, r.height].join(','));
            }));
        }
        </script>"#;
    let mut page = load(html, RuntimeConfig::default(), transport);
    let mut expected = Vec::new();
    let mut loads = Vec::new();
    for (index, row) in rows.iter().chain([&rows[1]]).enumerate() {
        let (name, _, size) = *row;
        let style = if index >= 5 { "aspect-ratio:1/1" } else { "" };
        for tag in ["img", "object"] {
            js(&mut page, &format!("probe('{tag}','{name}','{style}')"));
            page.poll(&mut FixedTextMeasurer);
            while page.outstanding > 0 {
                let done = page.worker.recv_timeout(Duration::from_secs(2)).expect("outstanding mock fetch");
                page.turn(Some(done), false, &mut FixedTextMeasurer);
            }
            frame(&mut page);
            let size = if index == 6 { "100,100" } else { size };
            expected.push(format!("{tag}/{name}/{style}={size}"));
            loads.push(format!("{tag}/{name}/{style}=load"));
        }
    }
    let trace = js(&mut page, "trace.join('|')");
    assert_eq!(js(&mut page, "trace.length"), "14", "{trace}");
    assert_eq!(trace, loads.join("|"));
    assert_eq!(js(&mut page, "sizes.join('|')"), expected.join("|"));
}

fn integrity(bytes: &[u8]) -> String {
    use makepad_base64::{base64_encode, BASE64_STANDARD};
    let hash = makepad_web_crypto::digest(makepad_web_crypto::HashAlg::Sha256, bytes);
    format!("sha256-{}", String::from_utf8(base64_encode(&hash, &BASE64_STANDARD)).unwrap())
}

#[test]
fn integrity_eligibility_follows_author_cross_origin() {
    use crate::fetch_worker::{url_fetch_meta::check_integrity, FetchId, FetchJob, NavId, ResourceFetchOverride, ResourceKind};
    use crate::session_ext::CorsSetting;
    use makepad_web_net::{CredentialsMode, FetchMetadata, RedirectMode, RequestMode};
    let bytes = b"response";
    let font = ResourceKind::Font { face_id: 1 };
    for (kind, cors, expected) in [(font, None, RequestMode::NoCors), (font, Some(CorsSetting::Anonymous), RequestMode::Cors),
        (ResourceKind::Stylesheet { slot: 0, depth: 1 }, None, RequestMode::Cors)] {
        let mut job = FetchJob {
            nav_id: NavId(1), fetch_id: FetchId(1), kind, url: Url::parse("https://cdn.test/resource").unwrap(),
            origin: Some(Url::parse("https://example.test/").unwrap().origin()), allow_file: false, method: "GET".into(),
            headers: vec![], body: vec![], mode: RequestMode::Cors, credentials: CredentialsMode::SameOrigin, redirect: RedirectMode::Follow,
        };
        let modifiers = ResourceFetchOverride { cors, integrity: Some(integrity(bytes)), ..Default::default() };
        let c = modifiers.apply(&mut job, &mut FetchMetadata::default()).unwrap();
        let mode = c.eligibility_mode(job.mode);
        assert_eq!(mode, expected, "{kind:?}, cross-origin modifier {cors:?}");
        assert!(check_integrity(&c.metadata, mode, true, bytes).is_ok());
        let cross = check_integrity(&c.metadata, mode, false, bytes);
        if expected == RequestMode::Cors { assert!(cross.is_ok()); }
        else { assert_eq!(cross.unwrap_err(), "SRI requires CORS-eligible response"); }
        assert!(check_integrity(&c.metadata, mode, true, b"changed").is_err());
    }
}

#[test]
fn font_integrity_needs_cross_origin_modifier_cross_origin() {
    let font = crate::font_unit_metrics::tests::test_font();
    let hash = integrity(&font);
    let mut transport = MockTransport::default();
    let mut html = "<!doctype html><style>".to_owned();
    for (family, host, modifier) in [("Implicit", "cdn.test", ""), ("Explicit", "cdn.test", "cross-origin(anonymous)"),
        ("Local", "example.test", "")] {
        let url = Url::parse(&format!("https://{host}/{family}.ttf")).unwrap();
        let mut response = RawHttpResponse::new(200, font.clone());
        response.headers = vec![("Content-Type".into(), "font/ttf".into()), ("Access-Control-Allow-Origin".into(), "*".into())];
        transport.insert("GET", &url, response);
        html.push_str(&format!("@font-face{{font-family:{family};src:url('{url}' {modifier} integrity('{hash}'))}}"));
    }
    html.push_str("</style><p style='font-family:Implicit'>a</p><p style='font-family:Explicit'>b</p><p style='font-family:Local'>c</p>");
    let mut page = load(&html, RuntimeConfig::default(), transport);
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
    assert_eq!(js(&mut page, "Array.from(document.fonts, f=>f.family+'='+f.status).sort().join('|')"),
        "Explicit=loaded|Implicit=error|Local=loaded");
}

fn decoded_raster(page: &mut PageSession, orientation: u8, opaque: bool) -> (usize, makepad_web_types::ImageHandle, Size) {
    use crate::{fetch_worker::DecodedPayload, tree_build::ImageState};
    let idx = page.host.page.pictures.states.len();
    let rgba = vec![255,0,0,255, 0,0,255,255];
    let encoded = makepad_image_decode::encode_qoi_rgba(2, 1, &rgba).unwrap();
    let payload = DecodedPayload::ImageRgba { width: 2, height: 1, intrinsic: (2, 1), encoded, rgba,
        samples: Default::default(), exif_orientation: orientation, opaque };
    let (state, _) = crate::media_js::decoded_picture_state(&mut page.host, idx, payload);
    page.host.page.pictures.states.push(state);
    let ImageState::Raster { handle, size } = state else { panic!("expected raster") };
    (idx, handle, size)
}

#[test]
fn opaque_pictures_ignore_image_orientation_none() {
    let mut page = load("<i id='target' style='image-orientation:none'></i>", RuntimeConfig::default(), MockTransport::default());
    let node = page.host.page.dom.get_element_by_id(page.host.page.doc, "target").unwrap();
    let style = page.host.styles.elements[&node].clone();
    for opaque in [true, false] {
        let (idx, handle, size) = decoded_raster(&mut page, 6, opaque);
        page.host.page.pictures.wants_unoriented = true;
        page.host.upload_unoriented_pictures();
        let pictures = &page.host.page.pictures;
        assert_eq!(pictures.exif.get(&idx).copied(), (!opaque).then_some(6));
        let (used, used_size) = pictures.raster_for(idx, handle, size, &style);
        assert_eq!(used == handle, opaque);
        assert_eq!(used_size, if opaque { Size::new(2., 1.) } else { Size::new(1., 2.) });
    }
}

#[test]
fn starting_a_canvas_crossfade_only_repaints() {
    let mut p = load("<body><canvas id=c style='opacity:0.2'></canvas></body>", RuntimeConfig::default(), MockTransport::default());
    p.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
    let before = p.render_work().boxes_laid_out;
    assert_eq!(js(&mut p, "var canvas = document.getElementById('c');
        var fade = canvas.animate([{opacity:0.3}, {opacity:0.9}], {duration:1000,fill:'forwards'});
        getComputedStyle(canvas).opacity"), "0.3");
    p.advance_time(Duration::from_millis(500), true, &mut FixedTextMeasurer);
    assert_eq!(js(&mut p, "getComputedStyle(canvas).opacity"), "0.6");
    assert_eq!(p.render_work().boxes_laid_out, before);
    assert_eq!(js(&mut p, "canvas.animate([{width:'120px'}, {width:'180px'}], 1000); canvas.offsetWidth"), "120");
    assert!(p.render_work().boxes_laid_out > before);
}

#[test]
fn detached_canvas_and_svg_preparation_leave_the_document_alone() {
    let mut p = load("<body><div>Player</div></body>", RuntimeConfig::default(), MockTransport::default());
    let before = p.render_work().boxes_laid_out;
    assert_eq!(js(&mut p, "var canvas = document.createElement('canvas');
        var ctx = canvas.getContext('2d'); canvas.width = 120; canvas.height = 60;
        var icon = document.createElementNS('http://www.w3.org/2000/svg', 'use');
        var link = 'http://www.w3.org/1999/xlink';
        icon.setAttributeNS(link, 'xlink:href', '#start');
        icon.setAttributeNS(link, 'xlink:href', '#play');
        [ctx.canvas.width, ctx.canvas.height, icon.getAttributeNS(link, 'href')].join()"), "120,60,#play");
    assert_eq!(p.render_work().boxes_laid_out, before);
    assert_eq!(js(&mut p, "document.body.appendChild(canvas); canvas.offsetWidth"), "120");
    assert_eq!(js(&mut p, "canvas.width = 210; canvas.offsetWidth"), "210");
}

#[test]
fn canvas_draw_image_honours_canvas_image_orientation_none() {
    let mut page = load("<img id='srcPic'><canvas id='dst' width='2' height='2'></canvas>", RuntimeConfig::default(), MockTransport::default());
    let node = page.host.page.dom.get_element_by_id(page.host.page.doc, "srcPic").unwrap();
    let dst = page.host.page.dom.get_element_by_id(page.host.page.doc, "dst").unwrap();
    js(&mut page, "var ctx = dst.getContext('2d'); function drawPixels() { \
        ctx.clearRect(0,0,2,2); ctx.drawImage(srcPic,0,0); \
        try { const p = ctx.getImageData(0,0,2,2).data; \
            return [0,4,8,12].map(i => p[i] === 255 ? 'R' : p[i+2] === 255 ? 'B' : '.').join(''); } catch (e) { return e.name; } }");
    for (exif, opaque, orientation, expected) in [(3, false, "from-image", "RB.."), (3, false, "none", "BR.."),
        (3, true, "none", "RB.."), (6, false, "none", "B.R.")] {
        let (idx, _, _) = decoded_raster(&mut page, exif, opaque);
        page.host.page.pictures.images.insert(node, idx);
        // A CORS-approved picture may be read back; an opaque one taints the canvas it is drawn on.
        if !opaque { page.host.page.image_meta.insert(idx, (page.host.page.doc, crate::session_ext::CorsSetting::Anonymous)); }
        page.host.canvases.get_mut(&dst).unwrap().origin_clean = true;
        let read = js(&mut page, &format!("dst.style.imageOrientation='{orientation}'; drawPixels()"));
        let p = &page.host.canvases[&dst].srgb8();
        let drawn: String = [0, 4, 8, 12].iter().map(|&i| if p[i] == 255 { 'R' } else if p[i + 2] == 255 { 'B' } else { '.' }).collect();
        assert_eq!(drawn, expected, "EXIF {exif}, opaque={opaque}, image-orientation={orientation}");
        assert_eq!(read, if opaque { "SecurityError" } else { expected }, "script reads back only what it may read (opaque={opaque})");
    }
}

#[test]
fn intersection_observer_expands_clip_by_overflow_clip_margin() {
    let html = r#"<!doctype html><div id="box" style="width:100px;height:100px;position:relative;overflow:clip;overflow-clip-margin:20px">
        <div id="target" style="position:absolute;top:110px;width:10px;height:10px"></div></div>
        <script>var seen=[]; var observer=new IntersectionObserver(entries=>seen.push(entries[0].isIntersecting));
        observer.observe(target)</script>"#;
    let mut page = load(html, RuntimeConfig::default(), MockTransport::default());
    frame(&mut page);
    assert_eq!(js(&mut page, "seen.join(',')"), "true");
    js(&mut page, "box.style.overflowClipMargin='0px'");
    frame(&mut page);
    assert_eq!(js(&mut page, "seen.join(',')"), "true,false");
    for margin in ["0px", "20px"] {
        js(&mut page, &format!("box.style.overflow='hidden'; box.style.overflowClipMargin='{margin}'; \
            observer.unobserve(target); observer.observe(target); seen=[]"));
        frame(&mut page);
        assert_eq!(js(&mut page, "seen.join(',')"), "false", "hidden with margin {margin}");
    }
}

#[test]
fn focused_editing_host_clips_text_overflow() {
    use crate::tree_build::layout_id;
    use makepad_web_layout::LineItem;
    let html = "<!doctype html><style>div{width:40px;font-size:10px;overflow:hidden;white-space:nowrap;text-overflow:ellipsis}</style>\
        <section contenteditable=plaintext-only><div id=e tabindex=0>abcdefghijklmnop</div>\
        <div id=n tabindex=0 contenteditable=false>abcdefghijklmnop</div></section>";
    let mut page = load(html, RuntimeConfig::default(), MockTransport::default());
    let [edit, fixed] = ["e", "n"].map(|id| page.host.page.dom.get_element_by_id(page.host.page.doc, id).unwrap());
    let ends_in_ellipsis = |p: &PageSession, node| {
        let line = p.paint_tree().find(layout_id(node)).unwrap().lines.last().unwrap();
        line.items.iter().filter_map(|item| match item { LineItem::Text(t) => Some(t.text.as_str()), _ => None })
            .collect::<String>().ends_with('…')
    };
    assert!(ends_in_ellipsis(&page, edit), "ellipsis before focus");
    page.set_focus(Some(edit), &mut Vec::new());
    page.host.ensure_layout_for_js();
    assert!(!ends_in_ellipsis(&page, edit), "focused inherited editing host clips");
    page.set_focus(Some(fixed), &mut Vec::new());
    page.host.ensure_layout_for_js();
    assert!(ends_in_ellipsis(&page, edit), "blur restores the ellipsis");
    assert!(ends_in_ellipsis(&page, fixed), "a focused non-editable descendant keeps its ellipsis");
    js(&mut page, "e.focus()");
    assert!(!ends_in_ellipsis(&page, edit), "DOM focus clips the editable element");
    js(&mut page, "e.blur()");
    assert!(ends_in_ellipsis(&page, edit), "DOM blur restores its ellipsis");
}

#[test]
fn fe_blend_mode_reflects_as_svg_animated_enumeration() {
    let mut page = load("<svg><filter><feBlend id='parsed'/></filter></svg>", RuntimeConfig::default(), MockTransport::default());
    let result = js(&mut page, r#"(() => {
        function check(value, label) { if (!value) throw new Error(label); }
        const el = document.createElementNS('http://www.w3.org/2000/svg', 'feBlend'), mode = el.mode;
        check(parsed instanceof SVGFEBlendElement && el instanceof SVGElement, 'element interface');
        check(mode instanceof SVGAnimatedEnumeration && mode === el.mode, 'live wrapper');
        check(mode.baseVal === 1 && !el.hasAttribute('mode'), 'initial');
        el.setAttribute('mode','invalid');
        check(mode.baseVal === 1 && el.getAttribute('mode') === 'invalid', 'invalid attribute');
        const keywords = 'normal multiply screen darken lighten overlay color-dodge color-burn hard-light soft-light difference exclusion hue saturation color luminosity'.split(' ');
        check(el.SVG_FEBLEND_MODE_UNKNOWN === 0 && SVGFEBlendElement.SVG_FEBLEND_MODE_UNKNOWN === 0, 'unknown');
        keywords.forEach((s,i) => {
            const constant = 'SVG_FEBLEND_MODE_'+s.toUpperCase().replace('-','_');
            check(el[constant] === i+1 && SVGFEBlendElement[constant] === i+1, constant);
            el.setAttribute('mode', s);
            check(mode.baseVal === i+1 && mode.animVal === i+1, 'read '+s);
        });
        el.setAttribute('mode','lighten');
        for (const bad of [17,-1,0]) {
            let threw = false;
            try { mode.baseVal = bad; } catch(e) { threw = e instanceof TypeError; }
            check(threw && mode.baseVal === 5 && el.getAttribute('mode') === 'lighten', 'rejected '+bad);
        }
        keywords.forEach((s,i) => {
            mode.baseVal = i+1;
            check(el.getAttribute('mode') === s && mode.baseVal === i+1 && mode.animVal === i+1, 'write '+s);
        });
        mode.baseVal = 65538.75;
        check(el.getAttribute('mode') === 'multiply', 'unsigned short conversion');
        return 'ok';
    })()"#);
    assert_eq!(result, "ok");
}

#[test]
fn measured_extent_counts_leftward_overflow_of_block_rtl_roots() {
    for mode in ["vertical-rl", "sideways-rl", "horizontal-tb"] {
        let html = format!("<!doctype html><style>html{{writing-mode:{mode};width:400px;height:300px}}\
            body{{margin:0}}div{{position:absolute;left:-50px;top:0;width:10px;height:10px}}</style><div></div>");
        let page = load(&html, RuntimeConfig::default(), MockTransport::default());
        let tree = page.paint_tree();
        let root = tree.root().unwrap();
        let extent = crate::js_host::WebHost::measured_extent(tree).unwrap();
        let extra = if mode == "horizontal-tb" { 0. } else { 50. };
        assert_eq!(extent.width, root.border_box.width + extra, "{mode}");
    }
}

#[test]
fn ahem_rig_mirrors_font_ops_for_script_layout() {
    use crate::{FontHandle, ResourceOp};
    use makepad_web_paint::{AhemTextMeasurer, SoftwareTextMeasurer};
    use makepad_web_types::{FontSpec, TextMeasurer};
    use std::sync::Arc;
    let data = Arc::new(include_bytes!("../../../../widgets/resources/IBMPlexSans-Text.ttf").to_vec());
    let mut transport = MockTransport::default();
    let mut response = RawHttpResponse::new(200, data.as_ref().clone());
    response.headers.push(("Content-Type".into(), "font/ttf".into()));
    transport.insert("GET", &Url::parse("https://example.test/face.ttf").unwrap(), response);
    let html = "<!doctype html><style>@font-face{font-family:Article;src:url(face.ttf)}\
        #target{display:inline-block;font:20px Article}</style><span id='target'>a</span>";
    let config = RuntimeConfig { enable_ahem_font: true, ..Default::default() };
    let mut page = load(html, config, transport);
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
    assert!(!page.host.fonts.software.as_ref().unwrap().is_empty(), "downloaded face is mirrored");
    let handle = FontHandle(100);
    let put = |handle| ResourceOp::PutFont { handle, family: "Article".into(), weight_min: 400, weight_max: 400,
        italic: false, unicode_ranges: vec![], sfnt_bytes: data.clone() };
    let mut runner = SoftwareTextMeasurer::default();
    assert!(runner.fonts.put(handle.0, "Article", 400, 400, false, &[], &data));
    let spec = FontSpec { families: FontSpec::families_from_strs(&["Article"]), size_px: 20., ..Default::default() };
    let expected = runner.measure_width(&spec, "iiii").round();
    assert_ne!(expected, AhemTextMeasurer.measure_width(&spec, "iiii").round());
    assert_eq!(js(&mut page, "target.textContent='iiii'; target.offsetWidth"), expected.to_string(),
        "script-forced layout uses the same advances as the runner");

    let fonts = &mut page.host.fonts;
    fonts.mirror(&ResourceOp::Clear);
    assert!(fonts.software.as_ref().unwrap().is_empty());
    let second = FontHandle(101);
    fonts.mirror(&put(handle));
    fonts.mirror(&put(second));
    fonts.mirror(&ResourceOp::SetFontOrder { handles: vec![second, handle] });
    let mut snapshot = fonts.software.clone().unwrap();
    assert!(!snapshot.set_order(&[second.0, handle.0]), "mirror adopted requested order");
    assert!(snapshot.set_order(&[handle.0, second.0]), "both ordered handles exist");
    fonts.mirror(&ResourceOp::RemoveFont { handle });
    assert!(!fonts.software.as_ref().unwrap().is_empty(), "other face survives removal");
    fonts.mirror(&ResourceOp::RemoveFont { handle: second });
    assert!(fonts.software.as_ref().unwrap().is_empty());
    assert!(crate::fonts_js::DocumentFonts::for_document(&RuntimeConfig::default()).software.is_none());
}

#[test]
fn remembered_size_forgotten_when_auto_is_lost() {
    let html = "<!doctype html><style>#target{width:max-content;height:max-content}.auto{contain-intrinsic-size:auto 1px auto 2px}\
        .skip{content-visibility:hidden}#contents{width:100px;height:50px}</style>\
        <div id='target'><div id='contents'></div></div>";
    let mut page = load(html, RuntimeConfig::default(), MockTransport::default());
    assert_eq!(js(&mut page, "function size(){return [target.clientWidth,target.clientHeight].join(',')} \
        target.classList.add('auto');size()"), "100,50", "normal size");
    frame(&mut page);
    frame(&mut page);
    // All reads occur in the same script turn, with no rendering update between class changes.
    let sizes = js(&mut page, "target.classList.add('skip'); var remembered = size(); \
        target.classList.remove('auto'); var basic = size(); target.classList.add('auto'); [remembered,basic,size()].join('|')");
    assert_eq!(sizes, "100,50|0,0|1,2", "remembered, basic containment, then the auto fallback");
}

/// An inline style's SVG presentation properties read back through `element.style` (three.js
/// `SVGLoader` takes a path's `fill` from `node.style.fill`), for parsed SVG and HTML alike.
#[test]
fn inline_style_reads_back_svg_presentation_properties() {
    let mut page = load("<div id='d' style='fill: #00ff00; stroke-width: 2'></div>", RuntimeConfig::default(), MockTransport::default());
    let out = js(&mut page, "const doc = new DOMParser().parseFromString('<svg xmlns=\"http://www.w3.org/2000/svg\">\
        <g style=\"fill: #ffffff; stroke:#000000; stroke-width:0.172\"><path d=\"M0 0L1 1\" style=\"fill: red; fill: #cc7226\"/></g></svg>', 'image/svg+xml'); \
        const g = doc.querySelector('g'), p = doc.querySelector('path'); \
        [g.style.fill, g.style.stroke, g.style.strokeWidth, p.style.fill, p.style.stroke, d.style.fill, d.style.getPropertyValue('stroke-width'), d.style.color].join('|')");
    assert_eq!(out, "rgb(255, 255, 255)|rgb(0, 0, 0)|0.172|rgb(204, 114, 38)||rgb(0, 255, 0)|2|");
}

#[test]
fn iframe_pointer_capture_tracks_drag_inside_and_outside_frame() {
    let srcdoc = "<style>html,body,#c{margin:0;width:100%;height:100%;display:block}</style><canvas id=c></canvas><script>\
        window.log = [];\
        const c = document.getElementById('c');\
        c.addEventListener('pointerdown', e => {\
            c.setPointerCapture(e.pointerId);\
            window.log.push('down:' + e.clientX + ',' + e.clientY);\
            const onMove = m => window.log.push('move:' + m.clientX + ',' + m.clientY);\
            const onUp = u => {\
                window.log.push('up:' + u.clientX + ',' + u.clientY);\
                c.releasePointerCapture(u.pointerId);\
                c.ownerDocument.removeEventListener('pointermove', onMove);\
                c.ownerDocument.removeEventListener('pointerup', onUp);\
            };\
            c.ownerDocument.addEventListener('pointermove', onMove);\
            c.ownerDocument.addEventListener('pointerup', onUp);\
        });\
    </script>";
    let html = format!(
        "<!doctype html><style>html,body{{margin:0}}iframe{{position:fixed;left:100px;top:50px;width:200px;height:150px;border:0}}</style>\
         <iframe id=f srcdoc=\"{srcdoc}\"></iframe>"
    );
    let mut page = load(&html, RuntimeConfig::default(), MockTransport::default());
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
    frame(&mut page);
    let mut send = |ev| {
        page.handle_command(PageCommand::Input(ev), &mut FixedTextMeasurer);
        frame(&mut page);
    };
    send(makepad_web_types::WebInputEvent::MouseDown { x: 150.0, y: 100.0, button: 0, clicks: 1 });
    send(makepad_web_types::WebInputEvent::MouseMove { x: 180.0, y: 110.0 });
    send(makepad_web_types::WebInputEvent::MouseMove { x: 20.0, y: 30.0 });
    send(makepad_web_types::WebInputEvent::MouseUp { x: 20.0, y: 30.0, button: 0 });
    assert_eq!(js(&mut page, "document.getElementById('f').contentWindow.log.join('|')"),
        "down:50,50|move:80,60|move:-80,-20|up:-80,-20");
}
