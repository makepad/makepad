#![forbid(unsafe_code)]
//! Image preloads, `::selection` inheritance and `Animation.id`.

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

fn page(html: &str) -> PageSession {
    served_page(html, MockTransport::default())
}

fn served_page(html: &str, transport: MockTransport) -> PageSession {
    let mut page = PageSession::with_transport(Size::new(400., 300.), RuntimeConfig::default(), transport);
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


#[test]
fn an_image_preload_fetches_the_candidate_its_imagesizes_selects() {
    let mut transport = MockTransport::default();
    for file in ["narrow-small.png", "narrow-large.png", "wide-small.png", "wide-large.png"] {
        let url = Url::parse_with_base(file, &Url::parse("https://example.test/").unwrap()).unwrap();
        transport.insert("GET", &url, RawHttpResponse::new(200, b"not a picture".to_vec()));
    }
    let mut tab = served_page("<!doctype html>", transport);
    let reflected = eval(&mut tab, r#"
        var done = [];
        for (const [name, sizes] of [['narrow', '1px'], ['wide', '1000px']]) {
            const link = document.createElement('link');
            link.rel = 'preload'; link.as = 'IMAGE'; link.imageSizes = sizes;
            link.imageSrcset = `${name}-small.png 50w, ${name}-large.png 1000w`;
            link.onload = link.onerror = () => done.push(name);
            document.head.appendChild(link);
        }
        const link = document.head.lastChild;
        [link.as, link.imageSizes, link.getAttribute('imagesizes')].join()"#);
    assert_eq!(reflected, "image,1000px,1000px");
    // The fetches answer on the network worker, in real time.
    for _ in 0..500 {
        if eval(&mut tab, "done.length") == "2" { break; }
        std::thread::sleep(Duration::from_millis(1));
        tab.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    }
    assert_eq!(eval(&mut tab, r#"
        [done.sort().join(), performance.getEntriesByType('resource')
            .map(e => e.name.split('/').pop()).sort().join()].join('|')"#),
        "narrow,wide|narrow-small.png,wide-large.png");
}

#[test]
fn selection_styles_inherit_from_the_parents_and_keep_the_elements_font() {
    let mut tab = page("<!doctype html><style>#p { font-size: 10px } #p::selection { color: rgb(1, 2, 3); \
        background-color: rgb(4, 5, 6); font-size: 40px }</style><div id=p><span id=c>x</span></div>");
    assert_eq!(eval(&mut tab, r#"
        var s = getComputedStyle(document.getElementById('c'), '::selection');
        [s.color, s.backgroundColor, s.fontSize].join('|')"#), "rgb(1, 2, 3)|rgb(4, 5, 6)|10px");
}

#[test]
fn a_selection_rule_without_a_color_leaves_each_element_its_own() {
    let mut tab = page("<!doctype html><style>#p { color: rgb(9, 0, 0) } #c { color: rgb(0, 0, 9) } \
        #p::selection { background-color: rgb(4, 5, 6) }</style><div id=p><span id=c>x</span></div>");
    assert_eq!(eval(&mut tab, r#"
        var s = getComputedStyle(document.getElementById('c'), '::selection');
        [s.color, s.backgroundColor].join('|')"#), "rgb(0, 0, 9)|rgb(4, 5, 6)");
}

#[test]
fn an_animation_without_an_effect_keeps_its_id() {
    let mut tab = page("<!doctype html>");
    assert_eq!(eval(&mut tab, r#"
        var a = new Animation(), set = Object.getOwnPropertyDescriptor(Animation.prototype, 'id').set;
        var out = [a.id];
        a.id = 'foo'; out.push(a.id);
        set.call(a); out.push(a.id);
        out.join()"#), ",foo,undefined");
    assert_eq!(eval(&mut tab, "[document.body, new EventTarget()].map(t => { try { set.call(t, 'x') } catch (e) { return e.message } }).join()"),
        "Illegal invocation,Illegal invocation");
}

#[test]
fn an_unrendered_image_parses_its_dimension_attributes() {
    let mut tab = page("<!doctype html><div style='display: none'><img id=i width=' +10px' height='-0.5'></div>");
    assert_eq!(eval(&mut tab, "var i = document.getElementById('i'); [i.width, i.height].join()"), "10,0");
}
