#![forbid(unsafe_code)]
//! `<object>`/`<embed>` documents, manual slots, container queries, and the responsive,
//! lazy, `::marker` and XML serialization hand-ons.

use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(3);

/// Answers `.html` addresses with a small document, `broken` ones with nothing an image
/// can read and everything else with an image.
struct Server;

impl NetTransport for Server {
    fn round_trip(&self, req: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let path = req.url.path();
        let (body, mime): (&[u8], _) = if path.ends_with(".html") {
            (b"<!doctype html><body><p id=in>inside</p></body>", "text/html")
        } else if path.contains("broken") {
            (b"", "image/png")
        } else {
            (b"<svg xmlns='http://www.w3.org/2000/svg' width='1' height='1'/>", "image/svg+xml")
        };
        let mut res = RawHttpResponse::new(200, body);
        res.headers.push(("Content-Type".into(), mime.into()));
        Ok(res)
    }
}

struct Tab(PageSession);

impl Tab {
    fn new(body: &str) -> Self {
        let mut page = PageSession::with_transport(Size::new(400., 300.), RuntimeConfig::default(), Server);
        page.handle_command(
            PageCommand::LoadHtml { base_url: "https://page.test/".into(), html: format!("<!doctype html><body>{body}") },
            &mut FixedTextMeasurer,
        );
        page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
        Self(page)
    }

    fn eval(&mut self, source: &str) -> String {
        let command = PageCommand::EvalJs { id: 1, source: source.into() };
        let value = self.0.handle_command(command, &mut FixedTextMeasurer).into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                assert!(ok, "{value} while evaluating {source}");
                Some(value)
            }
            _ => None,
        });
        self.0.poll_until_idle(&mut FixedTextMeasurer, WAIT);
        value.expect("eval result")
    }

    fn wait_for(&mut self, source: &str, expected: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let value = self.eval(source);
            if value == expected { return; }
            assert!(Instant::now() < deadline, "{source}: {value:?}, expected {expected:?}");
            self.0.poll(&mut FixedTextMeasurer);
            std::thread::yield_now();
        }
    }
}

#[test]
fn object_and_embed_documents_get_a_browsing_context() {
    let mut t = Tab::new(
        "<object id=o data=doc.html>fallback</object><embed id=e src=doc.html>\
         <object id=p data=picture.png></object>",
    );
    t.wait_for("o.contentDocument?.getElementById('in')?.textContent", "inside");
    assert_eq!(t.eval("o.offsetWidth + 'x' + o.offsetHeight + ' ' + e.offsetWidth"), "300x150 300");
    assert_eq!(t.eval("String(p.contentDocument)"), "null");
    // Naming a picture instead gives the context up.
    assert_eq!(t.eval("o.setAttribute('data', 'picture.png'); String(o.contentDocument)"), "null");
    t.eval("o.setAttribute('data', 'doc.html')");
    t.wait_for("o.contentDocument?.getElementById('in')?.textContent", "inside");
}

#[test]
fn manual_slot_assignment_drives_has_slotted_and_slotted_rules() {
    let mut t = Tab::new(
        "<div id=h><i id=a></i><i id=b></i></div><script>\
         const r = h.attachShadow({mode:'open', slotAssignment:'manual'});\
         r.innerHTML = '<style>slot:has-slotted{order:3} ::slotted(i){order:5}</style><slot></slot><slot></slot>';\
         </script>",
    );
    t.eval("var [s, u] = r.querySelectorAll('slot')");
    assert_eq!(t.eval("s.matches(':has-slotted') + ' ' + a.assignedSlot + ' ' + getComputedStyle(a).order"), "false null ");
    assert_eq!(t.eval("s.assign(a, b); s.matches(':has-slotted') + ' ' + s.assignedNodes().length + ' ' + getComputedStyle(a).order"), "true 2 5");
    assert_eq!(t.eval("u.assign(a); [s.assignedNodes().length, u.assignedNodes()[0] === a, a.assignedSlot === u].join()"), "1,true,true");
    assert_eq!(t.eval("r.slotAssignment"), "manual");
}

#[test]
fn containers_answer_by_name_font_and_writing_mode() {
    let mut t = Tab::new(
        "<style>#n{container-name:only} @container only {#i{order:1}}\
         #f{container-type:inline-size;font-size:40px;width:200px} @container (width >= 5em) {#i{z-index:1}}\
         @container (width >= 6em) {#i{z-index:2}}\
         #v{container-type:inline-size;writing-mode:vertical-rl;height:100px;width:200px}\
         @container (inline-size = 100px) {#j{order:2}}</style>\
         <div id=n><div id=f><div id=i></div></div></div><div id=v><div id=j></div></div>",
    );
    assert_eq!(t.eval("const c = getComputedStyle(i); c.order + ' ' + c.zIndex"), "1 1");
    assert_eq!(t.eval("getComputedStyle(j).order"), "2");
    assert_eq!(t.eval("n.style.containerName = 'other'; getComputedStyle(i).order"), "0");
}

#[test]
fn xml_serializer_closes_empty_elements() {
    let mut t = Tab::new("<div id=d><br><span></span></div>");
    assert_eq!(t.eval("new XMLSerializer().serializeToString(d)"), "<div id=\"d\"><br /><span></span></div>");
}

#[test]
fn a_resized_frame_selects_its_images_again() {
    let mut t = Tab::new("<iframe id=f style='width:50px'></iframe>");
    t.eval("var d = f.contentDocument; var i = d.createElement('img');\
        i.srcset = 'wide.png 100w, narrow.png 1w'; i.sizes = '(max-width: 100px) 1px, 100px'; d.body.append(i)");
    t.wait_for("i.currentSrc", "https://page.test/narrow.png");
    t.eval("var fired = ''; i.onload = i.onerror = () => fired = i.currentSrc; f.style.width = '200px'");
    // Frame ticks alone, with nothing forcing a layout.
    for _ in 0..20 { t.0.poll_until_idle(&mut FixedTextMeasurer, WAIT); }
    // The new source loads off the page's thread.
    t.wait_for("fired", "https://page.test/wide.png");
}

#[test]
fn turning_eager_fetches_the_held_source() {
    let mut t = Tab::new("<div style='display:none'><img id=i loading=lazy></div>");
    t.eval("i.src = 'held.png'");
    assert_eq!(t.eval("i.complete"), "false");
    t.eval("i.loading = 'eager'");
    t.wait_for("i.complete + ' ' + i.currentSrc", "true https://page.test/held.png");
}

#[test]
fn list_item_markers_take_the_ua_defaults() {
    let mut t = Tab::new("<style>li{text-transform:uppercase}</style><ul><li id=l>x</ul><div id=d></div>");
    assert_eq!(
        t.eval("const m = getComputedStyle(l, '::marker');\
            [m.unicodeBidi, m.fontVariantNumeric, m.textTransform].join()"),
        "isolate,tabular-nums,none"
    );
    assert_eq!(t.eval("getComputedStyle(d, '::marker').unicodeBidi"), "normal");
}

#[test]
fn srcdoc_style_urls_resolve_against_the_container() {
    let mut t = Tab::new(
        "<iframe id=f srcdoc=\"<style>p{background-image:url(a.png)}</style><p id=p>x\"></iframe>",
    );
    t.wait_for(
        "f.contentWindow.getComputedStyle(f.contentDocument.getElementById('p')).backgroundImage",
        "url(\"https://page.test/a.png\")",
    );
}

#[test]
fn a_parsed_frame_image_selects_again_on_resize() {
    let mut t = Tab::new(
        "<iframe id=f style='width:100px' srcdoc=\"<img srcset='small.png 200w, large.png 800w' sizes=100vw>\"></iframe>",
    );
    t.wait_for("f.contentDocument.querySelector('img')?.currentSrc", "https://page.test/small.png");
    t.eval("var fired = ''; var i = f.contentDocument.querySelector('img');\
        i.onload = i.onerror = () => fired = i.currentSrc; f.style.width = '1000px'");
    t.wait_for("fired", "https://page.test/large.png");
}

#[test]
fn a_broken_source_picked_on_resize_fires_nothing() {
    let mut t = Tab::new(
        "<iframe id=f style='width:100px' srcdoc=\"<img srcset='small.png 200w, broken.png 800w' sizes=100vw>\"></iframe>",
    );
    t.wait_for("f.contentDocument.querySelector('img')?.currentSrc", "https://page.test/small.png");
    t.eval("var fired = ''; var i = f.contentDocument.querySelector('img');\
        i.onload = i.onerror = e => fired += e.type; f.style.width = '1000px'");
    t.wait_for("i.complete + ' ' + i.currentSrc", "true https://page.test/broken.png");
    for _ in 0..3 { t.0.poll_until_idle(&mut FixedTextMeasurer, WAIT); }
    assert_eq!(t.eval("fired"), "");
}
