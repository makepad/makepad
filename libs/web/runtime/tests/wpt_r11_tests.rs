#![forbid(unsafe_code)]
//! `@font-face` descriptors, `@position-try` text, highlight pseudo-elements, `::marker`
//! animations, SVG `<image>` loading and in-realm `structuredClone` of an `ImageBitmap`.

use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

fn page(html: &str) -> PageSession {
    let mut page = PageSession::new(Size::new(400., 300.), RuntimeConfig::default());
    page.handle_command(
        PageCommand::LoadHtml { base_url: "https://example.test/".into(), html: html.into() },
        &mut FixedTextMeasurer,
    );
    page
}

fn eval(page: &mut PageSession, script: &str) -> String {
    page.handle_command(
        PageCommand::EvalJs { id: 1, source: script.into() }, &mut FixedTextMeasurer,
    ).into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "script threw {value}: {script}");
            Some(value)
        }
        _ => None,
    }).expect("script result")
}

/// Runs tasks until `ready` reads as `true`.
fn settle(page: &mut PageSession, ready: &str) {
    for _ in 0..500 {
        if eval(page, ready) == "true" { return; }
        std::thread::sleep(Duration::from_millis(1));
        page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    }
    panic!("never became true: {ready}");
}

#[test]
fn font_face_descriptors_read_auto_and_ranges() {
    let mut tab = page("<style id=s>@font-face { font-family: T; font-weight: 100 900; font-style: oblique 10deg 20deg;
        font-width: auto; font-stretch: 75% 125%; } @font-face { font-weight: lighter; font-stretch: auto }</style>");
    let got = eval(&mut tab, r#"
        const [a, b] = [...s.sheet.cssRules].map(rule => rule.style);
        [a.fontWeight, a.getPropertyValue('font-style'), a.fontStretch, a.getPropertyValue('font-width'),
            a.fontFamily || a.getPropertyValue('font-family'), b.fontWeight, b.getPropertyValue('font-stretch')].join('|')"#);
    assert_eq!(got, "100 900|oblique 10deg 20deg|75% 125%|75% 125%|T||auto");
}

#[test]
fn position_try_keeps_only_its_declarations_and_needs_a_name() {
    let mut tab = page("<style id=s></style>");
    let got = eval(&mut tab, r#"
        s.sheet.insertRule('@position-try --a { top: 1px; color: red; left: 2px !important; --x: 1; }');
        let nameless;
        try { s.sheet.insertRule('@position-try { top: 1px; }'); } catch (e) { nameless = e.name; }
        s.sheet.insertRule('@position-try --b { @media print {} }', 1);
        [s.sheet.cssRules[0].cssText, nameless, s.sheet.cssRules[1].cssText].join('|')"#);
    assert_eq!(got, "@position-try --a { top: 1px; }|SyntaxError|@position-try --b { }");
}

#[test]
fn highlight_pseudo_elements_resolve_and_inherit() {
    let mut tab = page("<style>#p::target-text, #p::spelling-error { color: lime }
        #p::grammar-error { color: blue } #p::search-text { color: red }</style>
        <div id=p><span id=c>x</span></div>");
    let got = eval(&mut tab, r#"
        ['::target-text', '::search-text', '::spelling-error', '::grammar-error']
            .map(name => getComputedStyle(c, name).color).join('|')"#);
    assert_eq!(got, "rgb(0, 255, 0)|rgb(255, 0, 0)|rgb(0, 255, 0)|rgb(0, 0, 255)");
}

#[test]
fn a_marker_animation_leaves_its_list_item_alone() {
    let mut tab = page("<ul><li id=item>Item</li></ul>");
    let read = "[getComputedStyle(item, '::marker').color, getComputedStyle(item).color,
        getComputedStyle(item).opacity, getComputedStyle(item, '::marker').opacity].join('|')";
    eval(&mut tab, "window.run = item.animate({ opacity: [0.1, 0.1], color: ['green', 'green'] },
        { pseudoElement: '::marker', duration: Infinity }); 0");
    assert_eq!(eval(&mut tab, read), "rgb(0, 128, 0)|rgb(0, 0, 0)|1|1");
    eval(&mut tab, "run.cancel(); 0");
    assert_eq!(eval(&mut tab, read), "rgb(0, 0, 0)|rgb(0, 0, 0)|1|1");
}

#[test]
fn an_svg_image_loads_and_draws() {
    let mut tab = page("<body><canvas id=c width=4 height=4></canvas>");
    eval(&mut tab, r#"
        window.loaded = false;
        window.image = document.createElementNS('http://www.w3.org/2000/svg', 'image');
        image.onload = () => { loaded = true; };
        image.setAttributeNS('http://www.w3.org/1999/xlink', 'xlink:href',
            "data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' width='4' height='4'><rect width='4' height='4' fill='lime'/></svg>");
        document.body.appendChild(image); 0"#);
    settle(&mut tab, "loaded");
    let pixel = eval(&mut tab, "const ctx = c.getContext('2d'); ctx.drawImage(image, 0, 0);
        ctx.getImageData(1, 1, 1, 1).data.join()");
    assert_eq!(pixel, "0,255,0,255");
}

#[test]
fn structured_clone_copies_an_image_bitmap() {
    let mut tab = page("<body>");
    eval(&mut tab, "window.size = ''; createImageBitmap(new ImageData(3, 2)).then(bitmap => {
        const copy = structuredClone(bitmap);
        size = [copy instanceof ImageBitmap, copy !== bitmap, copy.width, copy.height].join();
    }); 0");
    settle(&mut tab, "size !== ''");
    assert_eq!(eval(&mut tab, "size"), "true,true,3,2");
}
