//! Where scrolling comes to rest: CSS Scroll Snap 1 and 2, what keys and wheels scroll (CSS
//! Overflow 3, CSS Overscroll Behavior 1) and scrolling a target into view. Also the geometry
//! CSSOM View tells of boxes in perspective, in frames and inside an `<svg>`.

use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};
use std::time::Duration;

struct Tab(PageSession);

impl Tab {
    fn new(css: &str, body: &str) -> Self {
        let mut page = PageSession::new(Size::new(400.0, 300.0), RuntimeConfig::default());
        let html = format!("<!DOCTYPE html><style>body{{margin:0}}{css}</style><body>{body}</body>");
        page.handle_command(PageCommand::LoadHtml { base_url: "https://scroll.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
        let mut tab = Self(page);
        tab.rest();
        tab
    }

    fn eval(&mut self, source: &str) -> String {
        let events = self.0.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        events.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => Some(if ok { value } else { panic!("{source}: {value}") }),
            _ => None,
        }).expect("an eval result")
    }

    fn input(&mut self, input: WebInputEvent) {
        self.0.handle_command(PageCommand::Input(input), &mut FixedTextMeasurer);
    }

    fn key(&mut self, key: &str) {
        self.input(WebInputEvent::KeyDown { key: key.into(), code: key.into(), shift: false, ctrl: false, alt: false, meta: false });
    }

    fn wheel(&mut self, dx: f32, dy: f32) {
        self.input(WebInputEvent::Wheel { x: 20.0, y: 20.0, dx, dy });
    }

    /// Runs frames until every smooth scroll has ended and its events are told.
    fn rest(&mut self) {
        for _ in 0..4 { self.0.advance_time(Duration::from_millis(150), true, &mut FixedTextMeasurer); }
    }

    fn at(&mut self, id: &str) -> String {
        self.rest();
        self.eval(&format!("{id}.scrollLeft + ' ' + {id}.scrollTop"))
    }
}

const PAGES: &str = "#s{width:200px;height:100px;overflow:scroll;scroll-snap-type:y mandatory} #s>div{height:100px;scroll-snap-align:start}";
const FOUR: &str = "<div id=s><div id=a></div><div id=b></div><div id=c></div><div id=d></div></div>";

#[test]
fn a_scroll_rests_where_its_intent_leads() {
    let mut t = Tab::new(PAGES, FOUR);
    for (step, rest) in [
        ("s.scrollTo(0, 130)", "0 100"),
        ("s.scrollBy(0, 10)", "0 200"),
        ("s.scrollBy(0, -10)", "0 100"),
        ("s.scrollTo(0, 260)", "0 300"),
        ("s.scrollTop = 40", "0 0"),
        ("c.style.scrollSnapStop = 'always'; s.offsetTop; s.scrollBy(0, 300)", "0 200"),
        ("s.style.scrollSnapType = 'y proximity'; s.offsetTop; s.scrollTo(0, 150)", "0 150"),
        ("s.scrollTo(0, 80)", "0 100"),
    ] {
        t.eval(step);
        assert_eq!(t.at("s"), rest, "{step}");
    }
}

#[test]
fn keys_and_wheels_go_to_the_next_position() {
    let mut t = Tab::new(PAGES, FOUR);
    t.input(WebInputEvent::MouseDown { x: 20.0, y: 20.0, button: 0, clicks: 1 });
    t.input(WebInputEvent::MouseUp { x: 20.0, y: 20.0, button: 0 });
    for (key, rest) in [("ArrowDown", "0 100"), ("PageDown", "0 200"), ("End", "0 300"), ("ArrowUp", "0 200"), ("Home", "0 0")] {
        t.key(key);
        assert_eq!(t.at("s"), rest, "{key}");
    }
    t.wheel(0.0, 10.0);
    assert_eq!(t.at("s"), "0 0", "a small tick falls back");
    t.wheel(0.0, 45.0);
    assert_eq!(t.at("s"), "0 100", "a line or more goes on");
}

#[test]
fn an_area_larger_than_the_snapport_scrolls_freely_inside() {
    let mut t = Tab::new(PAGES, "<div id=s><div id=a></div><div id=b style='height:400px'></div><div id=c></div></div>");
    for (to, rest) in [(250, "0 250"), (380, "0 380"), (460, "0 500"), (60, "0 100")] {
        t.eval(&format!("s.scrollTo(0, {to})"));
        assert_eq!(t.at("s"), rest, "{to}");
    }
}

#[test]
fn a_layout_takes_the_container_along_with_what_it_is_snapped_to() {
    let mut t = Tab::new(PAGES, FOUR);
    t.eval("s.scrollTo(0, 200); a.style.height = '150px'");
    assert_eq!(t.at("s"), "0 250", "the area snapped to grew an offset");
    t.eval("c.remove()");
    assert_eq!(t.at("s"), "0 250", "the next area took its place");
    // Of two areas aligned together the one with the focus is followed.
    let mut t = Tab::new("#s{width:200px;height:100px;overflow:scroll;scroll-snap-type:y mandatory} #s>div{height:100px} .x{width:90px;float:left;height:100px;scroll-snap-align:start}",
        "<div id=s><div></div><div id=r><div class=x id=l tabindex=0></div><div class=x id=m tabindex=0></div></div><div></div><div></div></div>");
    t.eval("s.scrollTo(0, 100); m.focus({preventScroll:true}); m.style.marginTop = '40px'");
    assert_eq!(t.at("s"), "0 140");
}

#[test]
fn snap_events_tell_of_new_targets_once() {
    let mut t = Tab::new(PAGES, FOUR);
    t.eval("var log = []; for (const k of ['scrollsnapchanging', 'scrollsnapchange', 'scrollend'])
        s.addEventListener(k, e => log.push(k.slice(6) + (e.snapTargetBlock ? ':' + e.snapTargetBlock.id : '')))");
    t.eval("s.scrollTo(0, 130)");
    t.rest();
    assert_eq!(t.eval("log.splice(0).join()"), "snapchanging:b,snapchange:b,end");
    t.eval("s.scrollTo(0, 90)");
    t.rest();
    assert_eq!(t.eval("log.splice(0).join()"), "", "back where it was");
    t.eval("b.remove()");
    t.rest();
    assert_eq!(t.eval("log.filter(l => l != 'end').join()"), "snapchanging:c,snapchange:c");
}

#[test]
fn scroll_initial_target_holds_until_the_first_scroll() {
    let mut t = Tab::new("#s{width:200px;height:100px;overflow:scroll} #s>div{height:100px} #c{scroll-initial-target:nearest}", FOUR);
    assert_eq!(t.at("s"), "0 200");
    t.eval("a.style.height = '130px'");
    assert_eq!(t.at("s"), "0 230", "it follows while nobody scrolled");
    t.eval("s.scrollTo(0, 10); a.style.height = '100px'");
    assert_eq!(t.at("s"), "0 10");
    t.eval("s.scrollTo(0, 0); document.body.style.paddingTop = '7px'; a.style.height = '120px'");
    assert_eq!(t.at("s"), "0 0", "the start of the box is a place to scroll to as well");
}

#[test]
fn overscroll_behavior_keeps_a_scroll_from_the_page() {
    let css = "#s{width:200px;height:100px;overflow:scroll} #s>div{height:20px} #p{height:2000px;width:2000px}";
    let mut t = Tab::new(css, "<div id=s><div></div></div><div id=p></div>");
    t.wheel(30.0, 30.0);
    assert_eq!(t.at("document.documentElement"), "30 30");
    t.eval("scrollTo(0, 0); s.style.overscrollBehaviorY = 'contain'");
    t.wheel(30.0, 30.0);
    assert_eq!(t.at("document.documentElement"), "30 0", "one axis chains on");
    t.eval("scrollTo(0, 0); s.style.overscrollBehaviorY = ''; document.documentElement.style.overflowY = 'hidden'");
    t.wheel(0.0, 30.0);
    assert_eq!(t.at("document.documentElement"), "0 0", "the user does not scroll a hidden overflow");
}

#[test]
fn keys_scroll_around_the_last_press_after_it_is_gone() {
    let css = "#o,#s{height:200px;overflow:auto} #p,#q,#r{height:2000px}";
    let mut t = Tab::new(css, "<div id=o><div id=s><p id=x>text</p><div id=p></div></div><div id=q></div></div><div id=r></div>");
    t.input(WebInputEvent::MouseDown { x: 20.0, y: 25.0, button: 0, clicks: 1 });
    t.input(WebInputEvent::MouseUp { x: 20.0, y: 25.0, button: 0 });
    t.eval("x.remove()");
    t.key("ArrowDown");
    assert_eq!(t.at("s"), "0 40");
    t.eval("s.remove()");
    t.key("ArrowDown");
    assert_eq!(t.at("o"), "0 40");
    assert_eq!(t.at("document.documentElement"), "0 0");
}

#[test]
fn a_target_goes_where_its_margin_padding_and_alignment_say() {
    let css = "#s{width:200px;height:100px;overflow:scroll;scroll-padding-top:10px} #s>div{height:100px} html{scroll-padding-top:20px} #c{scroll-margin-top:5px}";
    let mut t = Tab::new(css, &format!("{FOUR}<div style='height:2000px'></div>"));
    t.eval("c.scrollIntoView()");
    assert_eq!(t.at("s"), "0 185");
    t.eval("s.scrollTo(0, 0); c.style.scrollSnapAlign = 'end'; location.hash = 'c'");
    assert_eq!(t.at("s"), "0 200");
    t.eval("s.scrollTo(0, 0); s.style.marginTop = '500px'; location.hash = ''; scrollTo(0, 0); location.hash = 's'");
    assert_eq!(t.at("document.documentElement"), "0 480", "the root's scroll-padding");
}

#[test]
fn a_scrolled_container_holds_what_it_shows_in_place() {
    let css = "html{height:3000px} #a,#b,#c{height:100px} #s{height:100px;width:200px;overflow:scroll}";
    let body = "<div id=a></div><div id=b>text</div><div id=c></div>";
    let mut t = Tab::new(css, body);
    for (step, rest) in [
        ("a.style.height = '150px'; scrollY", "0"),
        ("scrollTo(0, 160); a.style.height = '200px'; scrollY", "210"),
        ("a.style.height = '100px'; scrollY", "110"),
        ("a.before(Object.assign(document.createElement('p'), {id: 'p', style: 'margin:0;height:33.5px'})); scrollY", "143.5"),
        // A change of the anchor's own place is meant to be seen.
        ("b.style.marginTop = '20px'; p.style.height = '50px'; scrollY", "143.5"),
        // So is what leaves the flow.
        ("p.style.position = 'absolute'; a.style.height = '120px'; scrollY", "143.5"),
        ("p.remove(); a.style.height = '130px'; scrollY", "153.5"),
        ("document.body.style.overflowAnchor = 'none'; a.style.height = '100px'; scrollY", "153.5"),
    ] {
        assert_eq!(t.eval(&format!("String((() => {{ {} }})())", step.replace("; scrollY", "; return scrollY"))), rest, "{step}");
    }
}

#[test]
fn text_and_clipped_content_anchor() {
    // The line in view moves with the text before it.
    let mut t = Tab::new("html{height:3000px} body{width:60px;font:10px/100px monospace}", "aaaaaaaa <b id=b>bbbbbbbb</b> cccccccc");
    t.eval("scrollTo(0, 150); b.previousSibling.data = 'aaaaaaaa dddddddd '");
    assert_eq!(t.eval("String(scrollY)"), "250");
    // Content a scroll container hides is not in view; the box itself is.
    let css = "html{height:3000px} #s{height:100px;overflow:scroll} .r{height:100px}";
    let mut t = Tab::new(css, "<div id=s><div class=r id=x></div><div class=r></div><div class=r></div></div><div class=r id=y></div><div class=r id=z></div>");
    t.eval("s.scrollTo(0, 100); scrollTo(0, 150); x.style.height = '150px'; y.style.height = '130px'");
    assert_eq!(t.eval("s.scrollTop + ' ' + scrollY"), "150 150");
    // Neither text in an excluded inline box nor the space a box was moved out of is held on to.
    let mut t = Tab::new("html{height:3000px} #m{margin-bottom:50px;height:20px} #n{overflow-anchor:none}", "<div id=m></div><span id=n>one <i>two</i></span>");
    t.eval("scrollTo(0, 50); m.style.marginBottom = '100px'");
    assert_eq!(t.eval("String(scrollY)"), "50");
    let mut t = Tab::new("html{height:3000px} .r{height:100px} #up{position:relative;top:-900px;height:1000px}", "<div class=r><div id=up></div></div><div class=r id=x></div><div class=r></div>");
    t.eval("scrollTo(0, 250); x.style.height = '200px'");
    assert_eq!(t.eval("String(scrollY)"), "350");
    // A text control is held on to as a box, not by its value.
    let mut t = Tab::new("#k{height:300px;overflow:scroll} textarea{display:block;height:600px;padding:0;border:0;line-height:30px}", "<div id=k><textarea id=e></textarea></div>");
    t.eval("e.value = 'x\\n'.repeat(19); e.focus(); k.scrollTo(0, 300); var d = document.createElement('div'); d.style.height = '10px'; k.prepend(d)");
    assert_eq!(t.eval("String(k.scrollTop)"), "310");
}

#[test]
fn a_layout_that_takes_a_scroll_back_fires_no_event() {
    let mut t = Tab::new("html{height:3000px} #a{height:100px} #b{height:500px}", "<div id=a></div><div id=b></div>");
    t.eval("var n = 0; addEventListener('scroll', () => n++); scrollTo(0, 150)");
    t.rest();
    t.eval("a.style.height = '200px'; scrollY; a.style.height = '100px'; scrollY");
    t.rest();
    assert_eq!(t.eval("n + ' ' + scrollY"), "1 150");
    t.eval("a.style.height = '200px'");
    t.rest();
    assert_eq!(t.eval("n + ' ' + scrollY"), "2 250");
}

#[test]
fn a_key_stops_a_smooth_scroll_a_script_started() {
    let mut t = Tab::new("div{width:2000px;height:2000px}", "<div></div>");
    t.eval("window.ends = 0; document.addEventListener('scrollend', () => ends++); scrollTo({top: 900, behavior: 'smooth'})");
    t.0.advance_time(Duration::from_millis(100), true, &mut FixedTextMeasurer);
    t.key("ArrowLeft");
    t.rest();
    assert_eq!(t.eval("(scrollY > 0 && scrollY < 900) + ' ' + ends"), "true 1", "a key with nowhere to go");
    t.eval("scrollTo({top: 0, behavior: 'instant'})");
    t.rest();
    t.eval("ends = 0; scrollTo({top: 900, behavior: 'smooth'})");
    t.key("ArrowRight");
    t.rest();
    assert_eq!(t.eval("scrollX + ' ' + scrollY + ' ' + ends"), "40 0 1");
}

#[test]
fn home_and_end_leave_the_scrolled_state_alone() {
    let css = "#s{width:100px;height:100px;overflow:scroll;container-type:scroll-state} #s div{height:400px} \
        #t{margin:0;--d:no} @container scroll-state(scrolled: bottom){#t{--d:down}} @container scroll-state(scrolled: top){#t{--d:up}}";
    let mut t = Tab::new(css, "<div id=s><div><p id=t></p></div></div>");
    t.eval("s.focus()");
    for (key, seen) in [("End", "no 300"), ("Home", "no 0"), ("ArrowDown", "down 40"), ("End", "down 300"), ("ArrowUp", "up 260")] {
        t.key(key);
        t.rest();
        assert_eq!(t.eval("getComputedStyle(t).getPropertyValue('--d') + ' ' + s.scrollTop"), seen, "{key}");
    }
}

#[test]
fn snap_positions_follow_styles_and_fall_on_pixels() {
    let mut t = Tab::new(PAGES, FOUR);
    t.eval("b.style.height = '300px'; s.scrollTo(0, 100); b.style.scrollSnapAlign = 'end'");
    assert_eq!(t.at("s"), "0 100", "the area covers the snapport where it is");
    t.eval("c.style.marginTop = '0.3px'; s.scrollTo(0, 400)");
    assert_eq!(t.at("s"), "0 400");
    // A box that stops scrolling shows its start, and no script scrolls it.
    t.eval("s.style.overflow = 'visible'; s.offsetTop; s.scrollTop = 50");
    assert_eq!(t.at("s"), "0 0");
    t.eval("s.style.overflow = ''; s.style.scrollSnapType = 'none'");
    assert_eq!(t.at("s"), "0 0");
    // Its areas went to the scroll container around it meanwhile.
    let mut t = Tab::new("html{scroll-snap-type:y mandatory} #s{scroll-snap-type:y mandatory} #p{height:120px} #a{height:100px;scroll-snap-align:start} #q{height:2000px}",
        "<div id=s><div id=p></div><div id=a></div></div><div id=q></div>");
    assert_eq!(t.at("document.documentElement"), "0 120");
}

#[test]
fn a_box_the_user_can_scroll_takes_the_focus() {
    let css = "#s,#h,#k{width:200px;height:50px;overflow:scroll} #h{overflow:hidden} .r{height:500px}";
    let mut t = Tab::new(css, "<div id=s><div class=r></div></div><div id=h><div class=r></div></div><div id=k><div class=r><a id=l href=x>x</a></div></div>");
    t.key("Tab");
    assert_eq!(t.eval("document.activeElement.id"), "s", "a stop of its own");
    t.key("ArrowDown");
    assert_eq!(t.at("s"), "0 40");
    t.key("Tab");
    assert_eq!(t.eval("document.activeElement.id"), "l", "a box with a stop inside is none");
    t.eval("k.focus()");
    assert_eq!(t.eval("document.activeElement.id"), "k");
    t.eval("h.focus()");
    assert_eq!(t.eval("document.activeElement.id"), "k", "nobody scrolls hidden overflow");
}

#[test]
fn focus_and_typing_show_the_field() {
    let css = "#s{width:100px;height:100px;overflow-x:scroll;white-space:nowrap;font-size:0} #s>div{display:inline-block;width:60px;height:50px} input{display:block;margin-top:1000px;height:20px} p{height:2000px}";
    let mut t = Tab::new(css, "<div id=s><div></div><div id=a tabindex=0></div><div></div><div></div><div id=b tabindex=0></div></div><input id=i><p>");
    t.eval("a.focus()");
    assert_eq!(t.at("s"), "20 0", "partly in sight: by the shortest way");
    t.eval("b.focus()");
    assert_eq!(t.at("s"), "200 0", "out of sight: to the middle or as far as it goes");
    t.eval("i.focus(); scrollTo(0, 2000); document.documentElement.style.scrollPaddingTop = '30px'");
    t.rest();
    t.input(WebInputEvent::TextInput { text: "x".into() });
    assert_eq!(t.eval("i.value + ' ' + i.getBoundingClientRect().top"), "x 30");
}

#[test]
fn a_frame_scrolls_as_a_page_does() {
    let frame = |css: &str, body: &str| format!("<iframe id=f srcdoc=\"<!DOCTYPE html><style>body{{margin:0}} {css}</style>{body}\"></iframe>");
    let css = "iframe{width:200px;height:100px;border:0}";
    let rows = "<div id=a></div><div id=b></div><div id=c></div><div id=d></div>";
    let mut t = Tab::new(css, &frame("html{scroll-snap-type:y mandatory} div{height:100px;scroll-snap-align:start}", rows));
    t.eval("var w = f.contentWindow, d = f.contentDocument, log = [];
        for (const k of ['scroll', 'scrollsnapchange', 'scrollend']) d.addEventListener(k, e => log.push(k.slice(6) + (e.snapTargetBlock ? e.snapTargetBlock.id : '')));
        w.scrollTo(0, 130)");
    t.rest();
    assert_eq!(t.eval("w.scrollY + log.splice(0).join()"), "100,snapchangeb,end");
    assert_eq!(t.eval("d.getElementById('a').style.height = '150px'; String(w.scrollY)"), "150", "it stays with its area");
    t.rest();
    assert_eq!(t.eval("log.splice(0); w.scrollTo({top: 340, behavior: 'smooth'}); String(w.scrollY)"), "150");
    t.rest();
    assert_eq!(t.eval("w.scrollY + ' ' + log.at(-1) + log.at(-2)"), "350 endsnapchanged");
    t.wheel(0.0, -45.0);
    t.rest();
    assert_eq!(t.eval("String(w.scrollY)"), "250", "a wheel goes to the next area");
    let mut t = Tab::new(css, &frame("html{height:3000px} div{height:100px}", rows));
    assert_eq!(t.eval("f.contentWindow.scrollTo(0, 150); f.contentDocument.getElementById('a').style.height = '180px'; String(f.contentWindow.scrollY)"), "230");
    // The fragment of a frame's address shows its target, and the frame.
    let mut t = Tab::new(css, &format!("<div style='height:900px'></div>{}<div style='height:900px'></div>", frame("div{height:100px}", rows)));
    t.eval("f.contentWindow.location.hash = 'c'");
    t.rest();
    assert_eq!(t.eval("f.contentWindow.scrollY + ' ' + scrollY"), "200 900");
}

/// `getBoundingClientRect()` of an element, its sides joined by spaces.
const RECT: &str = "var R = e => { const r = e.getBoundingClientRect(); return [r.x, r.y, r.width, r.height].map(v => Math.round(v * 100) / 100).join(' ') }; \
    var at = (x, y) => document.elementFromPoint(x, y).id, all = (x, y) => document.elementsFromPoint(x, y).map(e => e.id || e.localName).join(' ');";

#[test]
fn elements_inside_an_svg_have_rects() {
    let mut t = Tab::new("svg{display:block;margin:10px} #turned{transform:rotate(90deg)} #boxed{transform-box:fill-box;transform-origin:center;transform:scale(2)}", "\
        <svg id=s width=200 height=100 viewBox='0 0 100 50'>\
        <g id=g transform='translate(10 5)'><rect id=r width=10 height=20 /><circle id=c cx=30 cy=10 r=5 /><rect id=none /></g>\
        <defs><path id=p d='M0 0h10v10z'/></defs><use id=u href='#p' x=50 y=20 />\
        <svg id=in x=60 width=20 height=20 viewBox='0 0 10 10'><line id=l x1=1 y1=2 x2=5 y2=2 stroke=red /></svg>\
        <rect id=turned x=0 y=-20 width=10 height=5 /><rect id=boxed x=80 y=30 width=10% height=4 /></svg>\
        <svg id=plain width=200 height=100><text id=t x=10 y=50 font-size=20>a <tspan id=ts dx=5 font-size=10>b</tspan></text>\
        <text id=end x=100 y=90 text-anchor=end>c</text></svg>");
    t.eval(RECT);
    for (id, rect) in [
        ("r", "30 20 20 40"), ("c", "80 30 20 20"), ("g", "30 20 70 40"), ("p", "0 0 0 0"), ("u", "110 50 20 20"),
        ("l", "134 18 16 0"), ("turned", "40 10 10 20"), ("boxed", "160 66 40 16"), ("none", "30 20 0 0"),
    ] {
        assert_eq!(t.eval(&format!("R({id})")), rect, "{id}");
    }
    // The sizes of text are the measurer's; what they add up to is not.
    assert_eq!(t.eval("{ const r = t.getBoundingClientRect(), s = ts.getBoundingClientRect(), e = end.getBoundingClientRect();
        [r.x, r.right === s.right, s.x > r.x + 5, s.height * 2 === r.height, Math.round(e.right), t.getClientRects().length].join() }"), "20,true,true,true,110,1");
    assert_eq!(t.eval("{ const n = t.firstChild, r = (from, to) => { const range = new Range; range.setStart(n, from); range.setEnd(n, to); return range.getBoundingClientRect() };
        const all = t.getBoundingClientRect(), a = r(0, 1), caret = r(1, 1); [r(0, 2).x === all.x, a.x === all.x, a.height === all.height, a.width > 0 && a.right < r(0, 2).right, caret.x === a.right, caret.width].join() }"),
        "true,true,true,true,true,0", "a range over part of the text");
    assert_eq!(t.eval("{ const range = new Range; range.selectNode(ts); String(range.getBoundingClientRect().x === ts.getBoundingClientRect().x) }"), "true");
    assert_eq!(t.eval("g.setAttribute('transform', 'scale(2)'); R(r)"), "10 10 40 80");
    assert_eq!(t.eval("r.style.display = 'none'; R(r)"), "0 0 0 0");
}

#[test]
fn a_pointer_finds_what_an_svg_shows() {
    let mut t = Tab::new("svg{display:block} #b{pointer-events:bounding-box} #b>g,#off{pointer-events:none} #p{pointer-events:auto}", "\
        <svg id=s width=200 height=100><rect id=r x=10 y=10 width=50 height=50 /><circle id=c cx=35 cy=35 r=20 fill=none stroke=red stroke-width=4 />\
        <rect id=off x=20 y=20 width=10 height=10 />\
        <g id=b><g><path id=p d='M100 10l40 0l0 40z'/></g></g><defs><rect id=d width=20 height=20 /></defs><use id=u href='#d' x=150 y=10 />\
        <clipPath id=k><rect y=70 width=10 height=10 /></clipPath><rect id=cut y=70 width=40 height=20 clip-path='url(#k)' transform='translate(0 0)'/>\
        <clipPath id=l><use href='#o' x=180 y=70 /></clipPath><defs><circle id=o cx=10 cy=10 r=10 /></defs><rect id=round x=180 y=70 width=20 height=20 clip-path='url(#l)'/>\
        <text id=t x=100 y=90 font-size=20>tt</text></svg>");
    t.eval(RECT);
    for (point, ids) in [
        ("35, 35", "r s body html"), ("35, 15", "c r s body html"), ("25, 25", "r s body html"), ("5, 5", "s body html"),
        ("135, 20", "p b s body html"), ("105, 45", "b s body html"), ("160, 20", "u s body html"), ("5, 75", "cut s body html"),
        ("20, 75", "s body html"), ("190, 80", "round s body html"), ("182, 72", "s body html"), ("105, 85", "t s body html"),
    ] {
        assert_eq!(t.eval(&format!("all({point})")), ids, "{point}");
        assert_eq!(t.eval(&format!("at({point})")), ids.split(' ').next().unwrap(), "{point}");
    }
    let mut inline = Tab::new("", "<a id=l href=x><svg id=s width=200 height=100><rect id=q width=90 height=90 /><rect id=r width=90 height=90 /><text id=t x=100 y=50><tspan id=n>tt</tspan></text></svg></a>");
    inline.eval(RECT);
    assert_eq!(inline.eval("all(20, 20) + ', ' + all(105, 45)"), "r q s l body html, n s l body html", "each once, an inline `<svg>` too");
    t.eval("var log = ''; c.onclick = e => log += e.target.id + ' ' + e.offsetX + ' ' + e.offsetY; c.style.cursor = 'pointer'");
    t.input(WebInputEvent::MouseDown { x: 35.0, y: 15.0, button: 0, clicks: 1 });
    t.input(WebInputEvent::MouseUp { x: 35.0, y: 15.0, button: 0 });
    assert_eq!(t.eval("log"), "c 35 15");
    assert_eq!(t.eval("c.matches(':hover') + ' ' + r.matches(':hover')"), "true false");
}

#[test]
fn what_an_svg_shows_scrolls_into_view() {
    let mut t = Tab::new("", "<svg width=3000 height=3000><g id=g transform='translate(1000 800)'><rect x=100 y=200 width=10 height=10 /></g></svg>");
    t.eval("g.scrollIntoView({block: 'start', inline: 'start'})");
    assert_eq!(t.at("document.documentElement"), "1100 1000");
}

#[test]
fn box_quads_follow_perspective_and_cross_frames() {
    let css = "#v{width:200px;height:200px;perspective:300px;perspective-origin:20% 80%} #k{transform-style:preserve-3d;transform:rotateX(20deg)} \
        #k>div,#f{width:80px;height:50px} #q{transform:translateZ(30px) rotateY(25deg)} #f{position:absolute;left:100px;top:40px;border:5px solid;transform:rotate(9deg)}";
    let mut t = Tab::new(css, "<div id=v><div id=k><div id=q></div></div></div><iframe id=f srcdoc=\"<!DOCTYPE html><style>body{margin:0}</style><div id=in style='width:20px;height:10px'></div>\"></iframe>");
    assert_eq!(t.eval("var r = q.getBoundingClientRect(), b = q.getBoxQuads()[0].getBounds();
        (r.width !== 80) + ' ' + ['x', 'y', 'width', 'height'].every(k => Math.abs(r[k] - b[k]) < .01)"), "true true");
    assert_eq!(t.eval("var local = q.getBoxQuads({relativeTo: q})[0]; [local.p1.x, local.p3.x, local.p3.y].map(Math.round).join()"), "0,80,50");
    // The inside of the frame starts past its border, turned with it.
    assert_eq!(t.eval("var i = f.contentDocument.getElementById('in'), o = i.getBoxQuads({relativeTo: f})[0];
        var back = i.convertPointFromNode(document.convertPointFromNode({x: 7, y: 3}, i), document);
        [o.p1.x, o.p1.y, o.p3.x, o.p3.y, back.x, back.y].map(Math.round).join()"), "5,5,25,15,7,3");
    assert_eq!(t.eval("f.contentDocument.elementsFromPoint(5, 5).map(e => e.id || e.localName).join() + f.contentDocument.elementsFromPoint(500, 5).length"), "in,body,html0");
}

#[test]
fn a_pseudo_element_over_another_box_is_listed_there() {
    let css = "div{position:absolute;left:0;top:0;width:50px;height:50px} #a::before{content:'';position:absolute;inset:0;z-index:1}";
    let mut t = Tab::new(css, "<div id=a></div><div id=b></div>");
    t.eval(RECT);
    assert_eq!(t.eval("all(20, 20)"), "a b a html");
}

#[test]
fn script_counts_boxes_and_scrolls_in_their_own_zoomed_pixels() {
    let mut t = Tab::new("body{margin:0} .p{position:relative;border:1px solid} .s{zoom:2;width:100px;height:100px;overflow:scroll;border:3px solid;margin:10px;scrollbar-width:none} .s div{height:250px}",
        "<div class=p><div class=s id=s><div></div></div></div><div id=m style='zoom:2'><div id=i style='zoom:.5;margin:4px'></div></div>");
    assert_eq!(t.eval("[s.offsetTop,s.offsetLeft,s.offsetWidth,s.offsetHeight,s.clientWidth,s.clientHeight,s.clientTop,s.clientLeft,s.scrollWidth,s.scrollHeight]+''"),
        "10,10,106,106,100,100,3,3,100,250");
    assert_eq!(t.eval("s.scrollTop=30;var a=s.scrollTop;s.scrollBy(0,10);[a,s.scrollTop,s.firstChild.getBoundingClientRect().top-s.getBoundingClientRect().top]+''"), "30,40,-74");
    assert_eq!(t.eval("s.scrollTop=999;s.scrollTop"), "150", "the scroll range is in those pixels too");
    assert_eq!(t.eval("[i.offsetParent.id,i.offsetLeft]+''"), "m,4", "offsets end where the zoom changes");
}

#[test]
fn a_range_has_the_boxes_of_what_it_selects_whole() {
    let mut t = Tab::new("#w div{height:30px} .c{display:contents !important} b{display:inline-block;width:10px;height:10px}",
        "<div id=w><p id=a style='margin:0;height:10px'>ab</p><div class=c><div id=x><b></b></div><div class=c><div id=y></div></div></div><p id=z style='margin:0'>cd</p></div>");
    t.eval("var r=document.createRange();var all=()=>[...r.getClientRects()].map(q=>[q.y,q.height]).join(' ')");
    assert_eq!(t.eval("r.setStartAfter(a);r.setEndBefore(z);all()"), "10,30 40,30", "the outermost boxes, through elements that have none");
    assert_eq!(t.eval("r.setStart(a.firstChild,1);r.setEnd(z,0);all().split(' ').length+'/'+Math.round(r.getBoundingClientRect().bottom)"), "3/70", "and the text an end lies in");
    assert_eq!(t.eval("r.setStart(w,1);r.setEnd(w,1);all()"), "", "a collapsed range selects nothing");
}

#[test]
fn a_page_at_rest_has_nothing_left_to_run() {
    let mut t = Tab::new("#p{width:200px;height:200px;overflow:scroll} #p>div{width:400px;height:400px;display:flex} .s{width:100px;height:100px;flex-shrink:0;overflow-x:clip;overflow-y:scroll;overscroll-behavior-y:contain} .s div{width:200px;height:200px}",
        "<div id=p><div><div class=s id=a><div></div></div><div class=s id=b><div></div></div><div class=s id=c><div></div></div></div></div>");
    t.eval("p.scrollTo(50,50);c.scrollTop=c.scrollHeight");
    t.rest();
    t.input(WebInputEvent::Wheel { x: 170., y: 20., dx: 0., dy: 50. });
    t.rest();
    assert_eq!(t.eval("[p.scrollLeft,p.scrollTop,c.scrollTop]+''"), "50,50,100");
    assert!(!t.0.has_pending_raf() && t.0.next_wakeup().is_none(), "{:?}", t.0.next_wakeup());
    t.eval("var fired=0;for(let i=1;i<=1000;i++)setTimeout(()=>fired++,i)");
    for _ in 0..2100 {
        let Some(step) = t.0.next_wakeup() else { break };
        t.0.advance_time(step, false, &mut FixedTextMeasurer);
    }
    assert_eq!(t.eval("fired"), "1000", "a wait as long as it says reaches each timer");
    let mut t = Tab::new("#s{height:200px;width:200px;overflow:hidden scroll;position:relative} #b{height:50px;margin-top:400px} .w{position:absolute;height:200vh;width:200vw}",
        "<div id=s><div class=w></div><div id=b></div></div>");
    t.eval("var ends=0,n=0;s.addEventListener('scrollend',()=>ends++);var id=setInterval(()=>{n++;b.scrollIntoView({block:'start',behavior:'smooth'});if(ends)clearInterval(id)})");
    for _ in 0..400 {
        let step = t.0.next_wakeup().unwrap_or(Duration::from_millis(16)).min(Duration::from_millis(16));
        t.0.advance_time(step, true, &mut FixedTextMeasurer);
    }
    assert_eq!(t.eval("[ends,s.scrollTop,n>9]+''"), "1,400,true", "asking for the same place again and again lets the scroll arrive");
}

#[test]
fn a_script_after_a_frame_hears_its_load() {
    let mut t = Tab::new("", "<iframe id=f srcdoc='<body style=height:900px><p id=p>hi'></iframe><script>var seen=[f.contentDocument.URL];f.addEventListener('load',()=>{seen.push(f.contentDocument.URL);f.contentWindow.scrollTo(0,40)})</script>
        <iframe id=g srcdoc=two onload='seen.push(g.srcdoc)'></iframe><iframe id=h></iframe><script>seen.push('next')</script><input id=i>");
    assert_eq!(t.eval("seen.join()"), "about:blank,about:srcdoc,next,two");
    assert_eq!(t.eval("f.contentWindow.scrollY"), "40");
    assert_eq!(t.eval("[f,g,h].map((e,i)=>window[i]===e.contentWindow).join()"), "true,true,true", "in the order the frames came");
    t.input(WebInputEvent::MouseDown { x: 50.0, y: 100.0, button: 0, clicks: 1 });
    assert_eq!(t.eval("document.activeElement.id"), "f", "the keys go to the frame pressed in");
    assert_eq!(t.eval("i.focus();i.blur();document.activeElement.tagName"), "BODY");
}

#[test]
fn the_target_of_the_address_matches_target() {
    let mut t = Tab::new("p{margin:0} div{height:500px} .pane{display:none} .pane:target{display:block} p:has(+ .pane:target){width:50px}", "<div></div><p id=p></p><div class=pane id=a></div><div class=pane id='b c'></div><div></div>");
    let shown = "[...document.querySelectorAll('.pane')].filter(e=>getComputedStyle(e).display!='none').map(e=>e.id).join()+' '+scrollY+' '+p.offsetWidth";
    t.eval("location.hash='a'");
    assert_eq!(t.eval(shown), "a 500 50", "what its styles show is there to scroll to");
    t.eval("location.hash='b c'");
    assert_eq!(t.eval(shown), "b c 500 400");
    t.eval("history.back()");
    t.rest();
    assert_eq!(t.eval(shown), "a 500 50");
    t.eval("location.hash='none'");
    assert_eq!(t.eval(shown).split(' ').next(), Some(""));
}

#[test]
fn pseudo_elements_and_columns_are_snap_areas() {
    let mut t = Tab::new("#s{overflow:scroll;width:200px;height:200px;scroll-snap-type:y mandatory;scrollbar-width:none;position:relative} .space{height:900px;width:900px;position:absolute}
        #s::before,#s::after{content:'';display:block;height:50px;width:50px;scroll-snap-align:start} #s::after{margin-top:100px} .off::after{content:none !important}
        .m{overflow:auto hidden;width:200px;height:100px;columns:200px;column-gap:0;column-fill:auto;scroll-snap-type:x mandatory;scrollbar-width:none} .m::column{scroll-snap-align:start} .m p{margin:0;height:100px}",
        "<div id=s><div class=space></div></div><div class=m id=m><p></p><p></p><p></p></div><div class=m id=r style='direction:rtl'><p></p><p></p><p></p></div>");
    t.eval("var seen=[];for(const k of ['scrollsnapchanging','scrollsnapchange'])s.addEventListener(k,e=>seen.push(k.slice(10)+':'+(e.snapTargetBlock&&e.snapTargetBlock.id)));s.scrollTo(0,100)");
    t.rest();
    assert_eq!(t.eval("seen+' '+s.scrollTop"), "changing:s,change:s 150", "from one pseudo-element to the other is a change of target");
    t.eval("s.className='off'");
    t.rest();
    assert_eq!(t.eval("s.scrollTop"), "0");
    t.eval("m.scrollTo(150,0);r.scrollTo(-150,0)");
    assert_eq!(t.at("m") + " " + &t.at("r"), "200 0 -200 0");
    t.eval("m.scrollTo(50,0);r.scrollTo(-50,0)");
    assert_eq!(t.at("m") + " " + &t.at("r"), "0 0 0 0");
}

#[test]
fn snap_positions_go_to_the_box_that_takes_them() {
    let mut t = Tab::new("#s{width:100px;height:100px;overflow:auto;scroll-snap-type:block mandatory} #s>div{height:100px} .x{scroll-snap-type:block mandatory} .a{height:100px;scroll-snap-align:center} .y{overflow:hidden}
        #o{position:relative;height:200px;width:100px;overflow:auto} #i{position:relative;top:1000px;height:150px;overflow:auto} #t{position:relative;top:-20px;height:40px;scroll-margin-top:40px} .tall{height:2000px}",
        "<div id=s><div></div><div class=x><div class=a></div></div><div class=a></div></div><div id=o><div id=i><div id=t></div><div class=tall></div></div><div class=tall></div></div>");
    assert_eq!(t.at("s"), "0 100", "a box with a snap type that does not scroll leaves the positions in it to the container");
    t.eval("s.children[1].className = 'y'");
    assert_eq!(t.at("s"), "0 200", "a box that scrolls takes them, with a snap type or without");
    assert_eq!(t.eval("s.scrollBy(0, -60); s.scrollTop"), "200");
    t.eval("t.scrollIntoView()");
    assert_eq!(t.at("o"), "0 960", "a container shows what the ones in it show, with the margin");
    t.eval("s.style.overflow='visible'");
    assert_eq!(t.at("s"), "0 0", "a box that no longer scrolls is at its start");
}
