//! `Element.pseudo()`, `CSSPseudoElement` and `event.pseudoTarget` (CSS Pseudo-Elements 4 §7, UI
//! Events), and the computed styles of pseudo-elements.

use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};
use std::time::Duration;

struct Tab(PageSession);

impl Tab {
    fn new(css: &str, body: &str) -> Self {
        let mut page = PageSession::new(Size::new(400.0, 300.0), RuntimeConfig::default());
        let html = format!("<!DOCTYPE html><style>body{{margin:0}}{css}</style><body>{body}</body>");
        page.handle_command(PageCommand::LoadHtml { base_url: "https://pseudo.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
        let mut tab = Self(page);
        tab.frames(2);
        tab
    }

    fn eval(&mut self, source: &str) -> String {
        let events = self.0.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        events.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => Some(if ok { value } else { panic!("{source}: {value}") }),
            _ => None,
        }).expect("an eval result")
    }

    fn check(&mut self, cases: &[(&str, &str)]) {
        for (source, expected) in cases { assert_eq!(self.eval(source), *expected, "{source}"); }
    }

    fn frames(&mut self, count: usize) {
        for _ in 0..count { self.0.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer); }
    }

    fn input(&mut self, input: WebInputEvent) { self.0.handle_command(PageCommand::Input(input), &mut FixedTextMeasurer); }
    fn down(&mut self, x: f32, y: f32) { self.input(WebInputEvent::MouseDown { x, y, button: 0, clicks: 1 }); }
    fn up(&mut self, x: f32, y: f32) { self.input(WebInputEvent::MouseUp { x, y, button: 0 }); }

    /// Presses at one point and releases at another, and returns what `LOG` heard.
    fn drag(&mut self, from: (f32, f32), to: (f32, f32)) -> String {
        self.eval("log.length = 0");
        self.input(WebInputEvent::MouseMove { x: from.0, y: from.1 });
        self.down(from.0, from.1);
        if from != to { self.input(WebInputEvent::MouseMove { x: to.0, y: to.1 }); }
        self.up(to.0, to.1);
        self.eval("log.join(' ')")
    }
}

/// `listen(el, ...kinds)` notes each event as `kind:target id[pseudoTarget's path]`.
const LOG: &str = "<script>
    var log = [], path = p => p === null ? '-' : p === undefined ? 'undefined' : p instanceof CSSPseudoElement ? (p.parent === p.element ? '' : path(p.parent)) + p.type : '?';
    function listen(el, ...kinds) { for (const k of kinds) el.addEventListener(k, e => log.push(`${k}:${e.target.id}[${path(e.pseudoTarget)}]`)); }
</script>";

#[test]
fn one_object_stands_for_each_pseudo_element() {
    let mut t = Tab::new("", "<div id=a></div><form id=f><input name=pseudo></form><div id=b></div>");
    t.check(&[
        ("[CSSPseudoElement.name, CSSPseudoElement.length, String(a.pseudo('::before'))].join()", "CSSPseudoElement,0,[object CSSPseudoElement]"),
        // Generated or not, connected or not.
        ("['::before', '::after', '::marker', '::backdrop', '::scroll-marker'].map(n => { const p = a.pseudo(n); \
          return p.type === n && p.element === a && p.parent === a && p === a.pseudo(n) }).join()", "true,true,true,true,true"),
        ("document.createElement('p').pseudo('::after').type", "::after"),
        ("[a.pseudo('::BEFORE') === a.pseudo('::before'), a.pseudo(':before') === a.pseudo('::before'), a.pseudo('::before') === b.pseudo('::before')].join()", "true,true,false"),
        ("['before', '', '::first-line', '::first-letter', '::selection', '::scroll-button(*)', '::scroll-marker-group', ':marker', '::before::marker', '::nope', null] \
          .map(n => String(a.pseudo(n))).join()", "null,null,null,null,null,null,null,null,null,null,null"),
        // Only a marker nests, and it is not the element's own.
        ("{ const m = a.pseudo('::before').pseudo('::marker'); [m.type, m.parent === a.pseudo('::before'), m.element === a, m === a.pseudo('::before').pseudo('::marker'), \
          m === a.pseudo('::marker'), m === a.pseudo('::after').pseudo('::marker'), m.pseudo('::marker'), a.pseudo('::before').pseudo('::before'), a.pseudo('::marker').pseudo('::marker')].join() }",
            "::marker,true,true,true,false,false,,,"),
        ("[Element.prototype.pseudo.length, CSSPseudoElement.prototype.pseudo.length, Object.keys(CSSPseudoElement.prototype).join(' '), Reflect.ownKeys(a).length].join()",
            "1,1,type element parent pseudo getBoxQuads convertQuadFromNode convertRectFromNode convertPointFromNode,0"),
        ("[() => new CSSPseudoElement, () => a.pseudo(), () => a.pseudo('::before').pseudo(), () => Element.prototype.pseudo.call(document, '::before'), \
          () => Object.getOwnPropertyDescriptor(CSSPseudoElement.prototype, 'type').get.call({})].map(f => { try { f(); return 'ok' } catch (e) { return e.name } }).join()",
            "TypeError,TypeError,TypeError,TypeError,TypeError"),
        // The wrapper of a form is an exotic object.
        ("[Element.prototype.pseudo.call(f, '::after') === Element.prototype.pseudo.call(f, '::after'), Element.prototype.pseudo.call(f, '::after').element === f].join()", "true,true"),
    ]);
}

#[test]
fn pointer_events_name_the_pseudo_element_they_are_on() {
    let mut t = Tab::new("#a{height:100px} #a::before,#a::after{content:'';display:block;height:40px} \
        #list{margin:0;padding-left:60px} li{height:20px;font-size:10px} #inner{list-style-position:inside} #n::after{content:'';display:list-item;height:20px} li,li::after{list-style-type:'mark'}",
        &format!("<div id=a></div><ul id=list><li id=out>x</li><li id=inner>x</li><li id=n style=display:block></li></ul>{LOG}"));
    t.eval("listen(document.body, 'pointermove', 'mousemove', 'pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click'); \
        listen(a, 'mouseover', 'pointerover', 'mouseenter', 'pointerenter', 'mouseout', 'mouseleave')");
    let events = |p: &str| ["mousedown", "pointerup", "mouseup", "click"].iter().fold(format!("pointerdown:a[{p}]"), |s, k| format!("{s} {k}:a[{p}]"));
    // Boundary events are about the element alone.
    assert_eq!(t.drag((10., 10.), (10., 10.)), format!("pointerover:a[-] pointerenter:a[-] mouseover:a[-] mouseenter:a[-] pointermove:a[::before] mousemove:a[::before] {}", events("::before")));
    assert_eq!(t.drag((10., 60.), (10., 60.)), format!("pointermove:a[::after] mousemove:a[::after] {}", events("::after")));
    assert_eq!(t.drag((10., 90.), (10., 90.)), format!("pointermove:a[-] mousemove:a[-] {}", events("-")));
    // A click is on what holds both the press and the release.
    t.eval("log = []; const all = log.push; log.push = s => s.startsWith('click') && all.call(log, s)");
    let click = |t: &mut Tab, from, to| t.drag(from, to);
    assert_eq!(click(&mut t, (10., 10.), (30., 20.)), "click:a[::before]");
    assert_eq!(click(&mut t, (10., 10.), (10., 60.)), "click:a[-]");
    assert_eq!(click(&mut t, (10., 60.), (10., 90.)), "click:a[-]");
    // The marker beside an item, the one at the start of its line, and one of a pseudo-element.
    let spot = |t: &mut Tab, el: &str, x: f32| { let y: f32 = t.eval(&format!("{el}.getBoundingClientRect().top + 6")).parse().unwrap(); (x, y) };
    for (el, x, expected) in [("out", 50., "click:out[::marker]"), ("out", 62., "click:out[-]"), ("inner", 62., "click:inner[::marker]"), ("n", 50., "click:n[::after::marker]"), ("n", 90., "click:n[::after]")] {
        let at = spot(&mut t, el, x);
        assert_eq!(click(&mut t, at, at), expected);
    }
    let (marker, after) = (spot(&mut t, "n", 50.), spot(&mut t, "n", 90.));
    assert_eq!(click(&mut t, marker, after), "click:n[::after]");
}

#[test]
fn a_pseudo_target_is_shown_only_where_its_element_is_the_target() {
    let mut t = Tab::new("", &format!("<div id=host></div>{LOG}<script>
        host.attachShadow({{ mode: 'open' }}).innerHTML = '<style>#inner::before{{content:\"\";display:block;height:40px}}</style><div id=inner></div>';
        var inner = host.shadowRoot.getElementById('inner'), kept;
        listen(inner, 'click'); listen(host, 'click'); listen(window, 'click');
        inner.addEventListener('click', e => {{ kept = e; host.append(document.createElement('i')); inner.remove(); log.push(path(e.pseudoTarget)); }});
    </script>"));
    // The object stays the same while listeners move the element about.
    assert_eq!(t.drag((10., 10.), (10., 10.)), "click:inner[::before] ::before click:host[-] click:host[-]");
    t.check(&[
        ("path(kept.pseudoTarget)", "-"),
        ("host.shadowRoot.append(inner); inner.dispatchEvent(new MouseEvent('click')); log.slice(-2).join(' ')", "click:inner[-] -"),
    ]);
}

#[test]
fn a_synthetic_event_has_no_pseudo_target() {
    let mut t = Tab::new("", "<div id=a></div>");
    t.check(&[
        ("{ const seen = []; for (const e of [new WheelEvent('e'), new KeyboardEvent('e'), new AnimationEvent('e', { pseudoElement: '::before' }), new TransitionEvent('e'), new Event('e')]) { \
            a.addEventListener('e', e => seen.push(String(e.pseudoTarget)), { once: true }); a.dispatchEvent(e) } seen.join() }", "null,null,null,null,undefined"),
        ("['Event', 'UIEvent', 'MouseEvent', 'PointerEvent', 'AnimationEvent', 'TransitionEvent'].map(n => Object.hasOwn(window[n].prototype, 'pseudoTarget')).join()",
            "false,true,false,false,true,true"),
    ]);
}

#[test]
fn a_pseudo_element_that_went_away_is_no_target() {
    let mut t = Tab::new("#a{height:100px} #a::after{content:'';display:block;height:100px} #a.off::after{content:none}", &format!("<div id=a></div>{LOG}"));
    t.eval("listen(a, 'mousedown', 'mouseup', 'click'); a.addEventListener('mousedown', () => a.className = 'off')");
    assert_eq!(t.drag((10., 10.), (10., 10.)), "mousedown:a[::after] mouseup:a[-] click:a[-]");
    // Gone between two events of one release.
    t.eval("a.className = ''; a.replaceWith(a.cloneNode()); listen(a, 'pointerup', 'mouseup', 'click'); \
        a.addEventListener('pointerup', () => { a.className = 'off'; a.offsetTop })");
    assert_eq!(t.drag((10., 10.), (10., 10.)), "pointerup:a[::after] mouseup:a[-] click:a[-]");
}

#[test]
fn generated_boxes_stay_known_through_a_local_relayout() {
    let mut t = Tab::new("#w{position:absolute;width:200px;height:100px;overflow:hidden} #a::before{content:'';display:block;height:40px}",
        &format!("<div id=w><div id=a><b id=c>x</b></div></div>{LOG}"));
    t.eval("listen(a, 'click')");
    for text in ["'a'", "'a longer text'"] {
        t.eval(&format!("c.textContent = {text}"));
        assert_eq!(t.drag((10., 10.), (10., 10.)), "click:a[::before]", "{text}");
    }
}

#[test]
fn pseudo_elements_have_box_quads() {
    let mut t = Tab::new("#a{position:absolute;left:10px;top:20px} #a::before{content:'';display:block;width:30px;height:10px;padding:5px;margin:2px;translate:100px} \
        #b{position:absolute;left:0;top:100px;width:200px} #b::after{content:'x y';padding:0 4px}", "<div id=a></div><p id=b>some</p>");
    t.eval("var r = (p, options) => p.getBoxQuads(options).map(q => { const b = q.getBounds(); return [b.x, b.y, b.width, b.height].join() }).join(' '), \
        before = a.pseudo('::before'), after = b.pseudo('::after'); ''");
    t.check(&[
        ("r(before)", "112,22,40,20"), ("r(before, {box: 'content'})", "117,27,30,10"), ("r(before, {box: 'margin', relativeTo: a})", "100,0,44,24"),
        ("r(a, {relativeTo: before})", "-102,-2,44,24"), ("a.convertPointFromNode({x: 1, y: 2}, before).x", "103"),
        ("r(after).split(' ').length", "1"), ("{ const [q] = after.getBoxQuads(); q.p1.x > 0 && q.p2.x > q.p1.x + 8 }", "true"),
        ("r(a.pseudo('::after')) + r(a.pseudo('::marker'))", ""),
        ("try { a.getBoxQuads.call({}) } catch (e) { e.name }", "TypeError"),
    ]);
}

#[test]
fn a_modal_dialog_takes_the_clicks_around_it() {
    let mut t = Tab::new("dialog{inset:0;width:100px;height:100px;padding:0;border:0;margin:auto}",
        &format!("<button id=under style='position:absolute;left:0;top:0;width:60px;height:60px'></button><dialog id=d><button id=in>x</button></dialog>{LOG}"));
    t.eval("listen(document, 'click'); d.showModal()");
    t.check(&[("d.getBoundingClientRect().x", "150")]);
    assert_eq!(t.drag((10., 10.), (10., 10.)), "click:d[::backdrop]");
    assert_eq!(t.drag((390., 290.), (390., 290.)), "click:d[::backdrop]");
    assert_eq!(t.drag((160., 190.), (160., 190.)), "click:d[-]");
    assert_eq!(t.drag((155., 105.), (155., 105.)), "click:in[-]");
    // A press in the dialog and a release beside it.
    assert_eq!(t.drag((160., 190.), (10., 10.)), "click:d[-]");
    // Content slotted into a dialog of a shadow tree is inside it.
    t.eval("d.close(); const host = document.createElement('div'); host.innerHTML = '<button id=slotted>x</button>'; document.body.append(host); \
        host.attachShadow({ mode: 'open' }).innerHTML = '<style>dialog{inset:0;width:100px;height:100px;padding:0;border:0;margin:auto}</style><dialog id=s><slot></slot></dialog>'; host.id = 'host'; \
        host.shadowRoot.getElementById('s').showModal()");
    assert_eq!(t.drag((155., 105.), (155., 105.)), "click:slotted[-]");
    assert_eq!(t.drag((10., 10.), (10., 10.)), "click:host[-]");
    t.eval("host.shadowRoot.getElementById('s').close()");
    assert_eq!(t.drag((10., 10.), (10., 10.)), "click:under[-]");
}

#[test]
fn scroll_markers_and_animations_name_their_pseudo_element() {
    let mut t = Tab::new("#s{scroll-marker-group:before;overflow:auto;width:200px;height:100px} #s::scroll-marker-group{height:30px} #m{height:300px} \
        #m::scroll-marker{content:'';display:block;width:40px;height:30px} @keyframes k{from{opacity:0}} #a::after{content:'x';animation:k 20ms}",
        &format!("<div id=s><div id=m></div></div><div id=a></div>{LOG}<script>listen(document, 'click', 'animationstart', 'animationend')</script>"));
    t.frames(6);
    t.check(&[("log.join(' ')", "animationstart:a[::after] animationend:a[::after]")]);
    assert_eq!(t.drag((10., 10.), (10., 10.)), "click:m[::scroll-marker]");
    // A marker has a style only in a group.
    t.check(&[("getComputedStyle(m, '::scroll-marker').display", "block"), ("s.style.scrollMarkerGroup = 'none'; getComputedStyle(m, '::scroll-marker').display", "")]);
}

#[test]
fn a_frame_has_pseudo_elements_of_its_own_realm() {
    let mut t = Tab::new("iframe{border:0;width:200px;height:100px;display:block}",
        "<iframe id=f srcdoc=\"<!doctype html><style>body{margin:0}p{margin:0;height:80px}p::before{content:'';display:block;height:40px}</style><p id=p></p>\"></iframe>");
    t.frames(6);
    t.check(&[
        ("var w = f.contentWindow, p = w.document.getElementById('p'), o = p.pseudo('::before'); [o instanceof w.CSSPseudoElement, o instanceof CSSPseudoElement, o.element === p, o === p.pseudo('::before')].join()",
            "true,false,true,true"),
        ("var seen; p.addEventListener('click', e => seen = e.pseudoTarget === o); seen", "undefined"),
    ]);
    t.down(10., 10.);
    t.up(10., 10.);
    t.check(&[("seen", "true")]);
}

#[test]
fn a_checkbox_without_its_native_look_is_a_plain_box() {
    let mut t = Tab::new("input{margin:0;display:block;width:40px;height:20px} .plain{appearance:none} \
        input::before{content:'';display:block;width:20px;height:10px} #auto{width:auto;height:auto}",
        &format!("<input type=checkbox id=a><input type=radio id=b class=plain><input id=c class=plain><input type=checkbox id=auto class=plain>{LOG}"));
    t.eval("listen(document, 'click')");
    assert_eq!(t.drag((5., 5.), (5., 5.)), "click:a[-]");
    assert_eq!(t.drag((5., 25.), (5., 25.)), "click:b[::before]");
    assert_eq!(t.drag((30., 25.), (30., 25.)), "click:b[-]");
    assert_eq!(t.drag((5., 45.), (5., 45.)), "click:c[-]");
    // It fits its contents, though it is a block.
    t.check(&[("[b.checked, auto.offsetWidth, auto.offsetHeight].join()", "true,20,10")]);
    t.eval("a.className = 'plain'; b.className = ''");
    assert_eq!(t.drag((5., 5.), (5., 5.)), "click:a[::before]");
    assert_eq!(t.drag((5., 25.), (5., 25.)), "click:b[-]");
}

#[test]
fn computed_styles_of_pseudo_elements() {
    let mut t = Tab::new("ul{padding-left:60px} li{font-size:10px;line-height:20px} #f{display:flex} #f::first-line,#g::first-line{color:lime;order:1} #p::picker(select){width:7px}",
        "<ul><li id=m>x</li></ul><div id=f></div><div id=g style=display:inline-grid></div><div id=p></div>");
    let size = "(s => s.width + ' ' + s.height)(getComputedStyle(m, '::marker'))";
    for (list, expected) in [("decimal", "18px 20px"), ("'st'", "12px 20px"), ("none", "auto auto")] {
        t.eval(&format!("m.style.listStyleType = \"{list}\""));
        t.check(&[(size, expected)]);
    }
    t.eval("m.style.listStyleType = 'decimal'; m.style.direction = 'rtl'");
    t.check(&[
        (size, "18px 20px"),
        // Only the properties of a line apply, in any container.
        ("[f, g].map(e => (s => s.color + s.order)(getComputedStyle(e, '::first-line'))).join()", "rgb(0, 255, 0)0,rgb(0, 255, 0)0"),
        ("['::picker(select)', '::picker', '::picker(p)'].map(n => getComputedStyle(p, n).width).join()", "7px,,"),
        // A pseudo-element no rule styles is an item all the same.
        ("[f, g, p].map(e => getComputedStyle(e, '::before').display + ' ' + getComputedStyle(e, '::after').display).join()", "block block,block block,inline inline"),
    ]);
}

#[test]
fn a_highlight_inherits_from_the_highlight_above() {
    let mut t = Tab::new("#o{font-size:20px;color:blue} #o::selection{text-shadow:lime 1em 0;color:color-mix(in srgb, red 50%, currentcolor)} \
        #p,#i{font-size:10px;color:lime} #i::selection{background:yellow;color:currentcolor} #ref{color:color-mix(in srgb, red 50%, lime)}",
        "<div id=o><p id=p><span id=i>x</span></p></div><div id=ref></div>");
    t.eval("var of = e => { const s = getComputedStyle(e, '::selection'); return [s.textShadow, s.backgroundColor, s.fontSize, s.color].join(' ') }");
    t.check(&[
        ("of(p) === 'rgb(0, 255, 0) 20px 0px 0px rgba(0, 0, 0, 0) 10px ' + getComputedStyle(ref).color", "true"),
        // Rules of its own leave the shadow to the one above.
        ("of(i)", "rgb(0, 255, 0) 20px 0px 0px rgb(255, 255, 0) 10px rgb(0, 255, 0)"),
        ("getComputedStyle(ref, '::selection').color === getComputedStyle(ref).color", "true"),
    ]);
}

#[test]
fn the_parts_of_a_view_transition_form_a_tree() {
    let mut t = Tab::new("", "<div id=a></div>");
    t.eval("var root = a.pseudo('::view-transition'), part = (n, name) => `::view-transition-${n}(${name})`, \
        chain = p => p === a ? '' : p.type + '<' + chain(p.parent)");
    t.check(&[
        ("chain(a.pseudo(part('new', 'x')))", "::view-transition-new<::view-transition-image-pair<::view-transition-group<::view-transition<"),
        ("{ const g = root.pseudo(part('group', 'x')), p = g.pseudo(part('image-pair', 'x')); \
          [g === a.pseudo('::VIEW-TRANSITION-GROUP(x)'), p.parent === g, p.pseudo(part('old', 'x')) === a.pseudo(part('old', 'x')), g === a.pseudo(part('group', 'X')), g.element === a].join() }",
            "true,true,true,false,true"),
        // Only a child, of the same name, is reached from a part.
        ("[root.pseudo(part('image-pair', 'x')), a.pseudo(part('group', 'x')).pseudo(part('new', 'x')), a.pseudo(part('group', 'x')).pseudo(part('image-pair', 'y')), \
          root.pseudo('::view-transition'), root.pseudo('::before'), a.pseudo('::before').pseudo(part('group', 'x')), a.pseudo(part('group', '*')), a.pseudo('::view-transition-group')].join()", ",,,,,,,"),
    ]);
}
