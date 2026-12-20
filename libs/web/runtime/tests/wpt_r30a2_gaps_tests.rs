#![forbid(unsafe_code)]
//! Values that only layout knows: anchored boxes and their used insets, `@container anchored()`,
//! SVG geometry and lengths, the families of a canvas font, and which contents are skipped.

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};
use std::time::Duration;

fn page_with(html: &str) -> PageSession {
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), MockTransport::default());
    let load = PageCommand::LoadHtml { base_url: "https://home.test/".into(), html: html.into() };
    page.handle_command(load, &mut FixedTextMeasurer);
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let command = PageCommand::EvalJs { id: 1, source: source.into() };
    let value = page.handle_command(command, &mut FixedTextMeasurer).into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "{value} while evaluating {source}");
            Some(value)
        }
        _ => None,
    });
    value.expect("eval result")
}

const ANCHORS: &str = "<style>
    body { margin: 0 }
    #cb { position: relative; width: 300px; height: 200px }
    .a { width: 50px; height: 20px }
    .named { anchor-name: --a }
    .t { position: absolute; position-anchor: --a; width: 10px; height: 10px }
    </style>";

#[test]
fn a_moved_anchor_name_moves_the_boxes_that_read_it() {
    let mut page = page_with(&format!("{ANCHORS}<div id=cb><div id=one class='a named'></div><div id=two class=a></div>\
        <div id=t class=t style='top: anchor(bottom); left: anchor(right)'></div></div>"));
    assert_eq!(eval(&mut page, "t.offsetLeft + ',' + t.offsetTop"), "50,20");
    assert_eq!(eval(&mut page, "one.classList.remove('named'); two.classList.add('named'); t.offsetLeft + ',' + t.offsetTop"), "50,40");
    assert_eq!(eval(&mut page, "two.style.width = '70px'; t.offsetLeft + ',' + t.offsetTop"), "70,40");
}

#[test]
fn computed_insets_and_margins_are_those_of_the_chosen_position() {
    let mut page = page_with(&format!("{ANCHORS}<style>
        #area {{ position-area: bottom right; margin: auto }}
        #plain {{ position-anchor: none }}
        #centered {{ justify-self: anchor-center; top: 5px }}
        #tried {{ left: 290px; top: 0; width: 40px; position-try-fallbacks: --other }}
        @position-try --other {{ left: anchor(left); top: anchor(bottom); margin-left: 3px }}
        #host::before {{ content: ''; position: absolute; position-anchor: --a; left: anchor(right); width: anchor-size(width); height: 4px }}
        </style>
        <div id=cb><div class='a named'></div><div id=area class=t></div><div id=plain class=t></div>
        <div id=centered class=t></div><div id=tried class=t></div><div id=host></div></div>"));
    let read = "((el, pseudo, ...names) => names.map(n => getComputedStyle(el, pseudo)[n]).join(' '))";
    assert_eq!(eval(&mut page, &format!("{read}(area, null, 'top', 'left', 'marginTop', 'marginLeft')")), "0px 0px 0px 0px");
    assert_eq!(eval(&mut page, &format!("{read}(centered, null, 'left', 'right', 'top')")), "0px 0px 5px");
    assert_eq!(eval(&mut page, &format!("{read}(tried, null, 'left', 'top', 'marginLeft')")), "0px 20px 3px");
    assert_eq!(eval(&mut page, &format!("{read}(host, '::before', 'left', 'width')")), "50px 50px");
}

#[test]
fn anchored_container_queries_follow_the_chosen_fallback() {
    let mut page = page_with(&format!("{ANCHORS}<style>
        #box {{ container-type: anchored; left: 0; top: anchor(bottom); position-try-fallbacks: --side }}
        @position-try --side {{ left: anchor(right); top: 0 }}
        #inner {{ color: rgb(1, 1, 1) }}
        @container anchored(fallback: --side) {{ #inner {{ color: rgb(2, 2, 2) }} }}
        </style>
        <div id=cb><div class='a named'></div><div id=box class=t><div id=inner></div></div></div>"));
    assert_eq!(eval(&mut page, "getComputedStyle(inner).color"), "rgb(1, 1, 1)");
    assert_eq!(eval(&mut page, "cb.style.height = '25px'; getComputedStyle(inner).color"), "rgb(2, 2, 2)");
    assert_eq!(eval(&mut page, "cb.style.height = '200px'; getComputedStyle(inner).color"), "rgb(1, 1, 1)");
}

const PICTURE: &str = "<body style='margin: 0'><svg id=svg width=200 height=100 viewBox='0 0 100 50'>
    <path id=path d='M0 0H30V40' /><rect id=rect x=10 y=5 width=20 height=10 />
    <g id=g transform='translate(5 5)'><circle id=circle cx=20 cy=20 r=10 /></g>
    <text id=text x=10 y=30 font-size=10>abcd</text></svg>";

#[test]
fn svg_shapes_measure_their_geometry() {
    let mut page = page_with(PICTURE);
    let at = "(p => [p.x, p.y].map(v => Math.round(v * 100) / 100).join())";
    let of = "(b => [b.x, b.y, b.width, b.height].map(v => Math.round(v * 100) / 100).join())";
    assert_eq!(eval(&mut page, "path.getTotalLength()"), "70");
    assert_eq!(eval(&mut page, &format!("{at}(path.getPointAtLength(50))")), "30,20");
    assert_eq!(eval(&mut page, &format!("{at}(path.getPointAtLength(1000))")), "30,40");
    assert_eq!(eval(&mut page, "rect.getTotalLength()"), "60");
    assert_eq!(eval(&mut page, &format!("{of}(rect.getBBox())")), "10,5,20,10");
    assert_eq!(eval(&mut page, &format!("{of}(circle.getBBox())")), "10,10,20,20");
    assert_eq!(eval(&mut page, "Math.abs(circle.getTotalLength() - 20 * Math.PI) < 0.1"), "true");
    assert_eq!(eval(&mut page, "[circle.isPointInFill({x: 20, y: 20}), circle.isPointInFill({x: 1, y: 1})].join()"), "true,false");
    assert_eq!(eval(&mut page, "rect.style.width = '30px'; rect.getTotalLength()"), "80");
    assert_eq!(eval(&mut page, "(m => [m.a, m.e, m.f].join())(circle.getCTM())"), "2,10,10");
    assert_eq!(eval(&mut page, "[path instanceof SVGGeometryElement, path instanceof SVGPathElement, 'getTotalLength' in g, \
        g instanceof SVGGraphicsElement, circle.ownerSVGElement === svg].join()"), "true,true,false,true,true");
    assert_eq!(eval(&mut page, "(r => { r.x = 12; r.y = 6; r.width = r.height = 2; \
        return [...svg.getIntersectionList(r, null)].map(e => e.id).join() + '/' + svg.checkEnclosure(rect, r); })(svg.createSVGRect())"), "path,rect/false");
}

#[test]
fn svg_text_measures_its_characters() {
    let mut page = page_with(PICTURE);
    assert_eq!(eval(&mut page, "text.getNumberOfChars()"), "4");
    assert_eq!(eval(&mut page, "Math.round(text.getComputedTextLength())"), "24");
    assert_eq!(eval(&mut page, "Math.round(text.getSubStringLength(1, 2))"), "12");
    assert_eq!(eval(&mut page, "[0, 1].map(i => Math.round(text.getStartPositionOfChar(i).x)).join()"), "10,16");
    assert_eq!(eval(&mut page, "text.getCharNumAtPosition({x: 17, y: 28})"), "1");
    assert_eq!(eval(&mut page, "try { text.getStartPositionOfChar(4) } catch (e) { e.name }"), "IndexSizeError");
}

#[test]
fn svg_lengths_resolve_the_units_of_their_container() {
    let mut page = page_with("<div style='container-type: size; width: 400px; height: 200px'>\
        <svg><rect id=rect width=10cqw height='2em' style='font-size: 8px' /></svg></div>");
    assert_eq!(eval(&mut page, "[rect.width.baseVal.value, rect.height.baseVal.value].join()"), "40,16");
    assert_eq!(eval(&mut page, "rect.width.baseVal.valueAsString = '5cqh'; rect.width.baseVal.value + ' ' + rect.getAttribute('width')"), "10 5cqh");
    assert_eq!(eval(&mut page, "rect.height.baseVal.value = 24; rect.getAttribute('height')"), "3em");
}

#[test]
fn a_canvas_font_keeps_a_quoted_generic_name_apart() {
    let mut page = page_with("<canvas id=c></canvas>");
    assert_eq!(eval(&mut page, "ctx = c.getContext('2d'); ctx.font = '10px \"serif\", serif'; ctx.font"), "10px \"serif\", serif");
}

fn frame(page: &mut PageSession) {
    page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
}

const SKIPPING: &str = "<style>
    body { margin: 0 }
    .auto { content-visibility: auto; contain-intrinsic-size: 10px }
    .kid { height: 40px }
    #space { height: 3000px }
    </style>
    <script>
    var told = [];
    document.addEventListener('contentvisibilityautostatechange', e => told.push(e.target.id + ':' + e.skipped));
    function news() { const all = told.join(); told = []; return all }
    </script>";

#[test]
fn auto_contents_are_skipped_until_they_are_near_or_used() {
    let mut page = page_with(&format!("{SKIPPING}<div id=near class=auto><div class=kid>near</div></div><div id=space tabindex=0></div>\
        <div id=far class=auto><div class=kid id=kid tabindex=0>far</div></div>"));
    for _ in 0..2 { frame(&mut page); }
    assert_eq!(eval(&mut page, "news()"), "near:false,far:true");
    let state = "[far.offsetHeight, far.innerText, kid.checkVisibility({ contentVisibilityAuto: true })].join()";
    assert_eq!(eval(&mut page, "[near.offsetHeight, near.innerText].join()"), "40,near");
    assert_eq!(eval(&mut page, state), "10,,false");
    // Contents someone uses show at once; the event waits for the rendering update.
    for (using, done) in [
        ("kid.focus({ preventScroll: true })", "space.focus({ preventScroll: true })"),
        ("getSelection().selectAllChildren(far)", "getSelection().empty()"),
    ] {
        assert_eq!(eval(&mut page, &format!("{using}; {state}")), "40,far,true", "{using}");
        for _ in 0..2 { frame(&mut page); }
        assert_eq!(eval(&mut page, "news()"), "far:false", "{using}");
        eval(&mut page, done);
        for _ in 0..2 { frame(&mut page); }
        assert_eq!(eval(&mut page, &format!("news() + ' ' + {state}")), "far:true 40,,false", "{done}: the size is remembered");
    }
    eval(&mut page, "scrollTo(0, 3000)");
    for _ in 0..2 { frame(&mut page); }
    assert_eq!(eval(&mut page, "news()"), "near:true,far:false");
    // Scrolling to what is skipped shows it first: its size may have changed meanwhile.
    for (show, size) in [("kid.scrollIntoView()", 100), ("kid.focus()", 200), ("location.hash = 'kid'", 300)] {
        eval(&mut page, "kid.blur(); location.hash = ''; scrollTo(0, 0)");
        for _ in 0..2 { frame(&mut page); }
        eval(&mut page, &format!("kid.style.height = '{size}px'"));
        let place = "[far.offsetHeight, kid.getBoundingClientRect().bottom <= innerHeight, scrollY > 2000].join()";
        assert_eq!(eval(&mut page, &format!("{show}; {place}")), format!("{size},true,true"), "{show}");
    }
    for _ in 0..2 { frame(&mut page); }
    eval(&mut page, "news()");
    eval(&mut page, "far.remove(); near.classList.remove('auto')");
    for _ in 0..2 { frame(&mut page); }
    assert_eq!(eval(&mut page, "news()"), "");
}

#[test]
fn nested_auto_contents_settle_in_one_update() {
    let mut page = page_with(&format!("{SKIPPING}<div id=near></div><div id=space></div>\
        <div id=far class=auto><div id=inner class=auto><div class=kid></div></div></div>"));
    for _ in 0..2 { frame(&mut page); }
    assert_eq!(eval(&mut page, "news()"), "far:true", "an element in skipped contents has no state");
    eval(&mut page, "near.innerHTML = '<div id=a class=auto><div id=b class=auto><div class=kid></div></div></div>';
        var sizes = []; new ResizeObserver(es => sizes.push(es[0].contentRect.height)).observe(a)");
    for _ in 0..2 { frame(&mut page); }
    assert_eq!(eval(&mut page, "news() + ' ' + sizes"), "a:false,b:false 40");
}

/// Runs the updates the page itself asks for.
fn settle(page: &mut PageSession) {
    for _ in 0..9 {
        if page.next_wakeup() != Some(Duration::ZERO) { return; }
        frame(page);
    }
    panic!("the page keeps asking for updates");
}

#[test]
fn contents_that_come_near_after_the_last_layout_are_shown() {
    let item = "<div class=auto style='contain-intrinsic-size: 10px 5000px'><div class=kid>x</div></div>";
    let mut page = page_with(&format!("{SKIPPING}{}<script>all = document.querySelectorAll('.auto'); all[1].scrollIntoView()</script>", item.repeat(4)));
    settle(&mut page);
    assert_eq!(eval(&mut page, "[...all].map(e => e.offsetHeight + e.innerText) + ' ' + scrollY"), "40x,40x,40x,40x 0", "wrong estimates");
    let mut page = page_with(&format!("{SKIPPING}<div id=near></div><div id=space></div><div id=far class=auto><div class=kid>x</div></div>\
        <script>new ResizeObserver(() => space.style.height = 0).observe(near)</script>"));
    settle(&mut page);
    assert_eq!(eval(&mut page, "far.offsetHeight + far.innerText"), "40x", "moved by an observer");
}

#[test]
fn observers_and_focus_pass_over_skipped_contents() {
    let mut page = page_with(&format!("{SKIPPING}<div id=box style='content-visibility: hidden; height: 100px'>\
        <div class=kid id=kid tabindex=0></div></div><script>
        var sizes = [], met = [];
        new ResizeObserver(es => sizes.push(es[0].contentRect.height)).observe(kid);
        new IntersectionObserver(es => met.push(es[0].isIntersecting)).observe(kid);
        </script>"));
    for _ in 0..3 { frame(&mut page); }
    assert_eq!(eval(&mut page, "kid.focus(); [sizes, met, document.activeElement.localName].join(' ')"), " false body");
    eval(&mut page, "box.style.contentVisibility = 'visible'");
    for _ in 0..3 { frame(&mut page); }
    assert_eq!(eval(&mut page, "kid.focus(); [sizes, met, document.activeElement.id].join(' ')"), "40 false,true kid");
}

#[test]
fn a_shown_popover_keeps_its_auto_ancestor_rendered() {
    let mut page = page_with(&format!("{SKIPPING}<div id=space></div>\
        <div id=far class=auto><div class=kid></div><div id=pop popover style='width: 30px'></div></div>"));
    for _ in 0..2 { frame(&mut page); }
    assert_eq!(eval(&mut page, "news() + ' ' + far.offsetHeight"), "far:true 10");
    // The UA adds 0.25em of padding and a medium border on each side.
    assert_eq!(eval(&mut page, "pop.showPopover();
        [far.offsetHeight, getComputedStyle(pop).width, pop.clientWidth, pop.offsetWidth].join(',')"), "40,30px,38,44");
    assert_eq!(eval(&mut page, "pop.checkVisibility({ contentVisibilityAuto: true })"), "true");
}

#[test]
fn container_queries_reach_what_is_not_rendered() {
    let mut page = page_with("<style>
        .c { container-type: size; width: 30px; height: 30px }
        @container (width: 30px) { .t { --x: 30 } }
        .none { display: none }
        .inline { display: inline }
        #unit { width: 10cqw }
        </style>
        <div class=c><div class=none><div class=t id=a></div><div class=c><div class=t id=b></div></div><div id=unit></div></div></div>
        <div class='c none'><div class=t id=c></div></div>
        <div class='c inline'><div class=t id=d></div></div>
        <div class=c><div class=t id=e></div></div>");
    assert_eq!(eval(&mut page, "[a, b, c, d, e].map(n => getComputedStyle(n).getPropertyValue('--x')).join()"), "30,,,,30");
    assert_eq!(eval(&mut page, "getComputedStyle(unit).width"), "3px");
}

#[test]
fn named_style_queries_follow_the_container() {
    let mut page = page_with("<style>
        #c { container-name: c }
        @container c style(--on: 1) { #deep { color: rgb(0, 128, 0) } }
        @container (width >= 0) { #pseudo::before { content: 'x' } }
        </style><div id=c><div><div id=deep></div></div></div><div id=pseudo></div>");
    let read = "getComputedStyle(deep).color";
    assert_eq!(eval(&mut page, read), "rgb(0, 0, 0)");
    assert_eq!(eval(&mut page, &format!("c.style.setProperty('--on', '1'); {read}")), "rgb(0, 128, 0)");
    assert_eq!(eval(&mut page, &format!("c.style.removeProperty('--on'); {read}")), "rgb(0, 0, 0)");
    assert_eq!(eval(&mut page, "getComputedStyle(pseudo, '::before').content"), "none");
}

#[test]
fn a_marker_waits_until_its_target_is_half_a_scrollport_away() {
    let mut page = page_with("<style>
        #s { overflow: auto; width: 100px; height: 100px; scroll-marker-group: after; container-type: inline-size }
        .item { height: 20px; margin-bottom: 280px }
        .item::scroll-marker { content: ''; color: red }
        .item::scroll-marker:target-current { color: green }
        #around { container-type: inline-size; width: 400px }
        @container (width = 400px) { #s::scroll-marker-group { --sized: around } }
        </style><div id=around><div id=s><div id=a class=item></div><div id=b class=item></div></div></div>");
    let mut current = |to: u32| {
        eval(&mut page, &format!("s.scrollTop = {to}"));
        frame(&mut page);
        eval(&mut page, "[a, b].filter(e => getComputedStyle(e, '::scroll-marker').color == 'rgb(0, 128, 0)').map(e => e.id).join()")
    };
    assert_eq!([current(0), current(200), current(260)], ["a", "a", "b"], "nearer than the first is not near enough");
    assert_eq!(eval(&mut page, "getComputedStyle(s, '::scroll-marker-group').getPropertyValue('--sized')"), "around");
}

fn drag(page: &mut PageSession, from: (f32, f32), to: (f32, f32)) {
    let down = WebInputEvent::MouseDown { x: from.0, y: from.1, button: 0, clicks: 1 };
    let up = WebInputEvent::MouseUp { x: to.0, y: to.1, button: 0 };
    for input in [down, WebInputEvent::MouseMove { x: to.0, y: to.1 }, WebInputEvent::MouseMove { x: to.0, y: to.1 }, up] {
        page.handle_command(PageCommand::Input(input), &mut FixedTextMeasurer);
    }
}

#[test]
fn the_corner_of_a_resizable_box_resizes_it() {
    let mut page = page_with("<style>
        body { margin: 0 }
        div { width: 100px; height: 100px; overflow: scroll; padding: 5px }
        div::before { content: ''; display: block; width: 1000px; height: 1000px }
        </style><div id=both style='resize: both'></div><div id=block style='resize: block; direction: rtl'></div><div id=plain></div>
        <script>var seen = []; for (const t of ['mousedown', 'mousemove', 'click']) addEventListener(t, e => seen.push(t + e.target.id))</script>");
    let resized = |page: &mut PageSession, from: (f32, f32), to: (f32, f32)| {
        drag(page, from, to);
        eval(page, "[both, block].map(e => e.style.width + '/' + e.style.height).join(' ') + ' ' + seen.splice(0)")
    };
    assert_eq!(resized(&mut page, (108., 107.), (128., 97.)), "120px/90px / ");
    assert_eq!(resized(&mut page, (2., 208.), (-40., 218.)), "120px/90px /110px ", "the corner is at the left");
    assert_eq!(resized(&mut page, (128., 98.), (0., 0.)), "5px/5px /110px ", "the least size is the resizer's");
    eval(&mut page, "both.style.width = 'calc(5px)'");
    assert_eq!(resized(&mut page, (13., 13.), (0., 0.)), "calc(5px)/5px /110px ", "the size stays");
    assert_eq!(resized(&mut page, (60., 60.), (70., 70.)), "calc(5px)/5px /110px mousedownblock,mousemoveblock,mousemoveblock,clickblock");
}

#[test]
fn a_box_in_a_scrolled_frame_resizes_too() {
    let mut page = page_with("<style>iframe { position: absolute; left: 20px; top: 30px; width: 300px; height: 200px; border: 3px solid }</style>
        <iframe id=f srcdoc=\"<!doctype html><style>body { margin: 50px 0 1000px } #box { width: 100px; height: 100px; overflow: scroll; resize: both }</style>
        <div id=box></div>\"></iframe>");
    for _ in 0..6 { frame(&mut page); }
    assert_eq!(eval(&mut page, "w = f.contentWindow; box = w.document.getElementById('box'); w.scrollTo(0, 40); box.getBoundingClientRect().y"), "10");
    let size = "box.style.width + '/' + box.style.height";
    drag(&mut page, (120., 140.), (140., 130.));
    assert_eq!(eval(&mut page, size), "120px/90px");
    drag(&mut page, (140., 130.), (440., 130.));
    assert_eq!(eval(&mut page, size), "420px/90px", "the pointer leaves the frame");
}

#[test]
fn inertness_is_a_property() {
    let mut page = page_with("<div style='interactivity: inert'><input id=a><div style='interactivity: auto'><input id=b></div></div>\
        <div inert><input id=c><dialog id=d><input id=e></dialog></div>");
    let focused = |page: &mut PageSession, ids: &str| eval(page, &format!("[{ids}].map(e => (e.focus(), e == document.activeElement)).join()"));
    assert_eq!(focused(&mut page, "a, b, c, e"), "false,true,false,false");
    assert_eq!(eval(&mut page, "d.showModal(); document.activeElement.id"), "e");
    assert_eq!(focused(&mut page, "a, c, e"), "false,false,true");
}

#[test]
fn find_selects_the_next_occurrence_shown() {
    let mut page = page_with("<p id=p>One  fish</p><p hidden>fish</p><p inert>fish</p><div id=host>slotted</div><b>two f<i>ish</i></b> Fishes\
        <script>host.attachShadow({ mode: 'open' }).innerHTML = 'shadow <slot></slot>'</script>");
    let found = "(() => { const s = getSelection(), e = s.anchorNode.parentNode; return e.localName + s.anchorOffset + ' ' + s.focusNode.parentNode.localName + s.focusOffset })()";
    let mut find = |args: &str| eval(&mut page, &format!("find({args}) + ' ' + {found}"));
    assert_eq!(find("'e fish'"), "true p2 p9");
    assert_eq!(find("'fish'"), "true b4 i3", "what is not shown is passed over");
    assert_eq!(find("'fish', true"), "false b4 i3");
    assert_eq!(find("'fish', false, false, false, true"), "false b4 i3", "not a whole word");
    assert_eq!(find("'fish'"), "true body1 body5");
    assert_eq!(find("'ONE', false, false, true"), "true p0 p3", "from the start again");
    assert_eq!(find("'fish'"), "true p5 p9");
    assert_eq!(find("'one', false, true"), "true p0 p3", "backwards");
    assert_eq!(find("''"), "false p0 p3");
    assert_eq!(eval(&mut page, "[find('shadow'), find('slotted'), find('two')].join()"), "true,true,true");
}
