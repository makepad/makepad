#![forbid(unsafe_code)]
//! Same-document view transitions: lifecycle, the pseudo-element tree and what it paints.

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{Color, DisplayItem, FixedTextMeasurer, PageCommand, PageEvent, Rect, Size, WebInputEvent};
use std::time::Duration;

fn page(html: &str) -> PageSession {
    let mut page = PageSession::with_transport(Size::new(400., 300.), RuntimeConfig::default(), MockTransport::default());
    page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    page
}

fn eval(page: &mut PageSession, script: &str) -> String {
    page.handle_command(PageCommand::EvalJs { id: 1, source: script.into() }, &mut FixedTextMeasurer).into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "script threw {value}: {script}");
            Some(value)
        }
        _ => None,
    }).expect("script result")
}

fn frames(page: &mut PageSession, n: usize) {
    for _ in 0..n { page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer); }
}

/// The viewport boxes of the filled rectangles of `color` in the frame, through its transforms and scrolls.
fn filled(page: &PageSession, color: Color) -> Vec<Rect> {
    let mut at = vec![[1f32, 0., 0., 1., 0., 0.]];
    let mut out = Vec::new();
    for item in &page.display_list().expect("a frame").items {
        let [a, b, c, d, e, f] = *at.last().unwrap();
        match item {
            DisplayItem::PushTransform([a2, b2, c2, d2, e2, f2]) => at.push([a * a2 + c * b2, b * a2 + d * b2,
                a * c2 + c * d2, b * c2 + d * d2, a * e2 + c * f2 + e, b * e2 + d * f2 + f]),
            DisplayItem::PushScroll { offset, .. } => at.push([a, b, c, d, e - a * offset.x - c * offset.y, f - b * offset.x - d * offset.y]),
            DisplayItem::PopTransform | DisplayItem::PopScroll => { at.pop(); }
            DisplayItem::FillRect { rect, color: c2, .. } if *c2 == color => {
                assert_eq!((b, c), (0., 0.));
                out.push(Rect::new(a * rect.x + e, d * rect.y + f, a * rect.width, d * rect.height));
            }
            _ => {}
        }
    }
    out
}

const RED: Color = Color { r: 255, g: 0, b: 0, a: 255 };
const LIME: Color = Color { r: 0, g: 255, b: 0, a: 255 };
const BLUE: Color = Color { r: 0, g: 0, b: 255, a: 255 };

/// A box that a transition moves from (20, 30) to (120, 60) and doubles, its morph paused.
const MORPH: &str = "<!doctype html><style>body{margin:0} #a{position:absolute;left:20px;top:30px;width:50px;height:40px;background:#f00;\
view-transition-name:a} .on #a{left:120px;top:60px;width:100px;height:80px;background:#0f0}\
::view-transition-group(*),::view-transition-old(*),::view-transition-new(*){animation-play-state:paused}</style><div id=a></div>";

#[test]
fn promises_callbacks_and_frames_run_in_order() {
    let mut tab = page("<!doctype html><style>::view-transition-group(*){animation-duration:48ms}</style><p>x");
    assert_eq!(eval(&mut tab, "
        var log = []; var say = s => () => log.push(s);
        var t = document.startViewTransition(() => { log.push('update'); requestAnimationFrame(say('raf')); return new Promise(r => release = r); });
        t.updateCallbackDone.then(() => { say('done')(); Promise.resolve().then(say('microtask')); }); t.ready.then(say('ready')); t.finished.then(say('finished'));
        [document.activeViewTransition === t, t.transitionRoot === document.documentElement, log.length].join()"), "true,true,0");
    frames(&mut tab, 3);
    assert_eq!(eval(&mut tab, "log.join()"), "update", "a pending update holds the frame callbacks");
    eval(&mut tab, "release()");
    frames(&mut tab, 2);
    assert_eq!(eval(&mut tab, "log.join()"), "update,done,ready,microtask,raf");
    frames(&mut tab, 6);
    assert_eq!(eval(&mut tab, "log.join() + document.activeViewTransition"), "update,done,ready,microtask,raf,finishednull");
}

#[test]
fn a_new_transition_a_resize_a_duplicate_name_or_a_late_update_skips_the_active_one() {
    let mut tab = page("<!doctype html><style>::view-transition-group(*){animation-duration:9s}</style><div id=a></div><div id=b></div>");
    eval(&mut tab, "var log = []; var go = (name, f) => { var t = document.startViewTransition(f);
        t.ready.then(() => log.push(name + ' ready'), e => log.push(name + ' ' + e.name)); t.finished.then(() => log.push(name + ' finished'));
        return t; }; var one = go('one', () => log.push('update one')); var two = go('two', () => log.push('update two')); 0");
    frames(&mut tab, 3);
    let log = |tab: &mut PageSession| eval(tab, "log.splice(0).join()");
    assert_eq!(log(&mut tab), "one AbortError,update one,one finished,update two,two ready", "a skipped transition still updates the page");
    eval(&mut tab, "two.skipTransition()");
    assert_eq!(log(&mut tab), "two finished");

    eval(&mut tab, "go('three'); 0");
    frames(&mut tab, 3);
    tab.handle_command(PageCommand::Input(WebInputEvent::Resize { width: 390., height: 300., dpi: 1. }), &mut FixedTextMeasurer);
    frames(&mut tab, 1);
    assert_eq!(log(&mut tab), "three ready,three finished");
    eval(&mut tab, "a.style.viewTransitionName = b.style.viewTransitionName = 'same'; go('four'); 0");
    frames(&mut tab, 2);
    assert_eq!(log(&mut tab), "four InvalidStateError,four finished");
    eval(&mut tab, "b.style.viewTransitionName = 'none'; go('five', () => new Promise(() => {})); 0");
    frames(&mut tab, 2);
    tab.advance_time(Duration::from_secs(5), true, &mut FixedTextMeasurer);
    assert_eq!(log(&mut tab), "five TimeoutError");
}

#[test]
fn wait_until_holds_the_end_and_a_failed_update_rejects_every_promise() {
    let mut tab = page("<!doctype html><style>::view-transition-group(*){animation:none}::view-transition-old(*),::view-transition-new(*){animation:none}</style>x");
    eval(&mut tab, "var out = []; var t = document.startViewTransition(); t.waitUntil(new Promise((_, no) => fail = no)); t.finished.then(() => out.push('end')); 0");
    frames(&mut tab, 6);
    assert_eq!(eval(&mut tab, "out.join()"), "");
    eval(&mut tab, "fail()");
    frames(&mut tab, 3);
    assert_eq!(eval(&mut tab, "out.splice(0).join()"), "end");
    eval(&mut tab, "var u = document.startViewTransition(() => Promise.reject('no'));
        for (const k of ['updateCallbackDone', 'ready', 'finished']) u[k].catch(e => out.push(k + e)); 0");
    frames(&mut tab, 2);
    assert_eq!(eval(&mut tab, "out.join()"), "updateCallbackDoneno,readyno,finishedno");
}

#[test]
fn the_tree_has_computed_styles_and_animations_of_its_originating_element() {
    let mut tab = page(MORPH);
    assert_eq!(eval(&mut tab, "var html = document.documentElement; var css = (p, k) => getComputedStyle(html, '::view-transition' + p)[k];
        [css('', 'position'), css('-group(a)', 'animationDuration'), css('-old(a)', 'animationName'), css('-group(*)', 'position')].join()"),
        "absolute,0.25s,none,", "the rules apply without a transition");
    eval(&mut tab, "var seen = []; html.addEventListener('animationstart', e => seen.push(e.animationName + e.pseudoElement + e.target.nodeName));
        document.startViewTransition(() => html.className = 'on'); 0");
    frames(&mut tab, 3);
    assert_eq!(eval(&mut tab, "['width', 'height', 'transform', 'animationName'].map(k => css('-group(a)', k)).join('|')"),
        "50px|40px|matrix(1, 0, 0, 1, 20, 30)|-ua-view-transition-group-anim-a");
    assert_eq!(eval(&mut tab, "var list = document.getAnimations(); var of = p => list.filter(a => a.effect.pseudoElement == '::view-transition-' + p);
        [of('group(a)').length, of('old(a)').length, of('new(a)').length, of('group(root)').length, html.getAnimations().length,
         of('group(a)')[0].effect.target === html, of('group(a)')[0].effect.getKeyframes().map(k => k.width + k.transform).join(' ')].join()"),
        "1,2,2,1,0,true,50pxmatrix(1, 0, 0, 1, 20, 30) 100pxmatrix(1, 0, 0, 1, 120, 60)");
    assert_eq!(eval(&mut tab, "seen.includes('-ua-view-transition-group-anim-a::view-transition-group(a)HTML')"), "true");
    // A seek shows at once, and script animates the pseudo-elements by name.
    assert_eq!(eval(&mut tab, "of('group(a)')[0].currentTime = 250; var w = css('-group(a)', 'width');
        var run = html.animate({ opacity: [0.25, 0.25] }, { duration: 1000, pseudoElement: '::view-transition-new(a)' });
        [w, run.effect.pseudoElement, css('-new(a)', 'opacity'), getComputedStyle(html).opacity].join()"), "100px,::view-transition-new(a),0.25,1");
    // An animation paused at its end is not over.
    eval(&mut tab, "document.getAnimations().forEach(a => { a.pause(); a.currentTime = 1e4; })");
    frames(&mut tab, 3);
    assert_eq!(eval(&mut tab, "document.activeViewTransition !== null"), "true");
}

#[test]
fn the_frame_shows_both_images_in_the_group() {
    let mut tab = page(MORPH);
    frames(&mut tab, 1);
    assert_eq!(filled(&tab, RED), [Rect::new(20., 30., 50., 40.)]);
    eval(&mut tab, "document.startViewTransition(() => document.documentElement.className = 'on'); 0");
    frames(&mut tab, 3);
    // At the start of the morph both are scaled to the old box.
    assert_eq!(filled(&tab, RED), [Rect::new(20., 30., 50., 40.)]);
    assert_eq!(filled(&tab, LIME), [Rect::new(20., 30., 50., 40.)]);
    eval(&mut tab, "document.getAnimations().forEach(a => a.currentTime = 250)");
    frames(&mut tab, 1);
    assert_eq!(filled(&tab, LIME), [Rect::new(120., 60., 100., 80.)]);
    // The live element keeps painting into its image, wherever the page scrolls.
    eval(&mut tab, "a.style.background = '#00f'; document.body.style.height = '2000px'; scrollTo(0, 10)");
    frames(&mut tab, 1);
    assert_eq!(filled(&tab, BLUE), [Rect::new(120., 50., 100., 80.)]);
    eval(&mut tab, "document.activeViewTransition.skipTransition()");
    frames(&mut tab, 1);
    assert_eq!((filled(&tab, RED).len(), filled(&tab, BLUE)), (0, vec![Rect::new(120., 50., 100., 80.)]));
}

#[test]
fn an_uncaptured_root_stays_live_under_the_tree() {
    let mut tab = page("<!doctype html><style>html{view-transition-name:none}body{margin:0;height:100px;background:#00f}#a{width:10px;height:10px;background:#f00;\
        view-transition-name:a}::view-transition{background:#0f0}::view-transition-group(*){animation-play-state:paused}</style><div id=a></div>");
    eval(&mut tab, "document.startViewTransition(() => { document.body.innerHTML = ''; }); 0");
    frames(&mut tab, 3);
    let order: Vec<Color> = tab.display_list().unwrap().items.iter().filter_map(|i| match i { DisplayItem::FillRect { color, .. } => Some(*color), _ => None }).collect();
    assert_eq!(order, [LIME, RED], "the removed element shows over the backdrop of the tree");
    assert_eq!(tab.display_list().unwrap().background, BLUE);
    assert_eq!(eval(&mut tab, "document.elementFromPoint(5, 50).nodeName"), "HTML");
}

#[test]
fn nested_groups_and_selectors_of_types_classes_and_only_children() {
    let mut tab = page("<!doctype html><style>body{margin:0}#p{position:absolute;left:100px;top:50px;width:60px;height:60px;border:3px solid;view-transition-name:p;view-transition-group:contain}\
        #c{position:absolute;left:10px;top:20px;width:10px;height:10px;view-transition-name:c;view-transition-class:k j}\
        ::view-transition-group(*){animation-play-state:paused}::view-transition-group(.j){top:1px}::view-transition-image-pair(c):only-child{left:2px}\
        ::view-transition-image-pair(p):only-child{left:3px} :root:active-view-transition-type(go) #p{z-index:7} :root:active-view-transition #c{z-index:8}</style><div id=p><div id=c></div></div>");
    let z = "[getComputedStyle(p).zIndex, getComputedStyle(c).zIndex, document.documentElement.matches(':active-view-transition-type(go, x)')].join()";
    assert_eq!(eval(&mut tab, z), "auto,auto,false");
    eval(&mut tab, "var t = document.startViewTransition({ types: ['go', 'none', '-ua-x'] }); 0");
    assert_eq!(eval(&mut tab, z), "7,8,true");
    assert_eq!(eval(&mut tab, "[t.types.size, document.documentElement.matches(':active-view-transition-type(none, -ua-x)')].join()"), "3,false");
    frames(&mut tab, 3);
    assert_eq!(eval(&mut tab, "var css = (p, k) => getComputedStyle(document.documentElement, '::view-transition-' + p)[k];
        [css('group(c)', 'transform'), css('group(c)', 'top'), css('image-pair(c)', 'left'), css('image-pair(p)', 'left'), css('group-children(p)', 'borderTopWidth')].join('|')"),
        "matrix(1, 0, 0, 1, 10, 20)|1px|2px|0px|3px");
    eval(&mut tab, "t.types.delete('go')");
    assert_eq!(eval(&mut tab, z), "auto,8,false");
    eval(&mut tab, "t.skipTransition()");
    assert_eq!(eval(&mut tab, z), "auto,auto,false");
}

#[test]
fn every_wait_until_promise_holds_the_end() {
    let mut tab = page("<!doctype html><style>::view-transition-group(*){animation-duration:1ms}</style>x");
    eval(&mut tab, "var out = []; var go = [];
        var run = n => { var t = document.startViewTransition(() => {}); for (let i = 0; i < n; i++) t.waitUntil(new Promise(r => go.push(r))); return t.finished; };
        run(1).then(() => { out.push('one'); return run(2); }).then(() => out.push('two')); 0");
    frames(&mut tab, 8);
    assert_eq!(eval(&mut tab, "out.join()"), "");
    eval(&mut tab, "go.shift()()");
    frames(&mut tab, 8);
    eval(&mut tab, "go.shift()()");
    frames(&mut tab, 4);
    assert_eq!(eval(&mut tab, "out.join()"), "one");
    eval(&mut tab, "go.shift()()");
    frames(&mut tab, 3);
    assert_eq!(eval(&mut tab, "out.join()"), "one,two");
}

#[test]
fn an_element_is_the_scope_of_its_own_transition() {
    let mut tab = page("<!doctype html><style>body{margin:0}#s{position:absolute;left:50px;top:40px;width:100px;height:80px;border:5px solid;transform:translate(10px)}\
        #c{position:absolute;left:10px;top:20px;width:20px;height:20px;background:#f00;view-transition-name:c}.on #c{left:50px;background:#0f0}\
        #o{position:absolute;top:200px;width:10px;height:10px}::view-transition-group(*){animation-play-state:paused}</style><div id=s><div id=c></div></div><div id=o></div>");
    eval(&mut tab, "var ticks = 0; var t = s.startViewTransition(() => { s.className = 'on'; o.style.background = '#00f';
        requestAnimationFrame(() => ticks++); return new Promise(r => release = r); }); 0");
    frames(&mut tab, 4);
    // Only the scope keeps its old painting while the update runs.
    let old = Rect::new(75., 65., 20., 20.);
    assert_eq!((filled(&tab, RED), filled(&tab, LIME), filled(&tab, BLUE)), (vec![old], vec![], vec![Rect::new(0., 200., 10., 10.)]));
    assert_eq!(eval(&mut tab, "[ticks, t.transitionRoot === s, s.activeViewTransition === t, document.activeViewTransition, s.matches(':active-view-transition')].join()"),
        "1,true,true,,true");
    eval(&mut tab, "release()");
    frames(&mut tab, 2);
    assert_eq!((filled(&tab, RED), filled(&tab, LIME)), (vec![old], vec![old]));
    assert_eq!(eval(&mut tab, "var css = (p, k) => getComputedStyle(s, '::view-transition' + p)[k];
        [css('', 'width'), css('-group(c)', 'transform'), css('-group(root)', 'width'), css('-group(root)', 'transform'),
         document.getAnimations().every(a => a.effect.target === s)].join('|')"),
        "100px|matrix(1, 0, 0, 1, 10, 20)|110px|matrix(1, 0, 0, 1, -5, -5)|true");
    assert_eq!(eval(&mut tab, "[[70, 50], [2, 202], [300, 100]].map(p => document.elementFromPoint(...p).id).join()"), "s,o,");
    eval(&mut tab, "t.skipTransition()");
    frames(&mut tab, 1);
    assert_eq!((filled(&tab, RED), filled(&tab, LIME)), (vec![], vec![Rect::new(115., 65., 20., 20.)]));
    eval(&mut tab, "var out = []; for (const e of [document.createElement('p'), document.documentElement]) e.startViewTransition().ready.then(() => out.push('ready'), e => out.push(e.name)); 0");
    frames(&mut tab, 3);
    assert_eq!(eval(&mut tab, "out.join()"), "InvalidStateError,ready");
}

#[test]
fn the_document_of_a_frame_shows_its_transition_in_the_frame() {
    let mut tab = page("<!doctype html><style>body{margin:0}iframe{position:absolute;left:100px;top:50px;width:120px;height:100px;border:0}</style>\
        <iframe id=f srcdoc='<!doctype html><style>body{margin:0}#a{width:20px;height:20px;background:#f00;view-transition-name:a}.on #a{width:40px;background:#0f0}\
        ::view-transition-group(*){animation-play-state:paused}</style><div id=a></div>'></iframe>");
    frames(&mut tab, 2);
    assert_eq!(filled(&tab, RED), [Rect::new(100., 50., 20., 20.)]);
    eval(&mut tab, "var d = f.contentDocument; d.startViewTransition(() => { d.documentElement.className = 'on'; return new Promise(r => release = r); }); 0");
    frames(&mut tab, 3);
    assert_eq!((filled(&tab, RED).len(), filled(&tab, LIME).len()), (1, 0));
    eval(&mut tab, "release()");
    frames(&mut tab, 2);
    // The new image keeps its aspect ratio in the width of the group.
    assert_eq!((filled(&tab, RED), filled(&tab, LIME)), (vec![Rect::new(100., 50., 20., 20.)], vec![Rect::new(100., 50., 20., 10.)]));
    eval(&mut tab, "d.activeViewTransition.skipTransition()");
    frames(&mut tab, 1);
    assert_eq!((filled(&tab, RED).len(), filled(&tab, LIME)), (0, vec![Rect::new(100., 50., 40., 20.)]));
}

#[test]
fn a_scope_keeps_its_size_while_its_update_runs() {
    for (zoom, full, empty) in [(1, "173.5,75.25", "50,30"), (2, "347,150.5", "100,60")] {
        let mut tab = page(&format!("<!doctype html><style>#s{{display:inline-block;padding:10px 20px;border:5px solid;zoom:{zoom}}}#c{{width:123.5px;height:45.25px}}\
            ::view-transition-group(*){{animation-duration:1ms}}</style><div id=s><div id=c></div></div>"));
        eval(&mut tab, "var size = () => { const r = s.getBoundingClientRect(); return [r.width, r.height, getComputedStyle(s).contain, getComputedStyle(s).containIntrinsicSize].join(); };\
            var out = [size()]; s.startViewTransition(() => { s.replaceChildren(); out.push(size()); }).finished.then(() => out.push(size())); 0");
        frames(&mut tab, 8);
        assert_eq!(eval(&mut tab, "out.join('|')"), format!("{full},none,none|{full},none,none|{empty},none,none"));
    }
}

#[test]
fn a_scope_takes_part_unless_a_rule_says_otherwise() {
    let mut tab = page("<!doctype html><style>#s{width:50px;height:50px;overflow:hidden}#s.out{view-transition-name:none}#s.flat{view-transition-group:normal}\
        #c{width:80px;height:20px;view-transition-name:c}::view-transition-group(*){animation-play-state:paused}</style><div id=s><div id=c></div></div>");
    for (class, parts) in [("", "group(root),image-pair(root),group(c)"), ("out", "group(c)"), ("flat", "group(root),image-pair(root),group(c)")] {
        eval(&mut tab, &format!("s.className = '{class}'; var t = s.startViewTransition(); 0"));
        frames(&mut tab, 3);
        // What is in a scope that clips is nested in its group, if its own rules do not refuse.
        assert_eq!(eval(&mut tab, "var has = p => getComputedStyle(s, '::view-transition-' + p).width.endsWith('px');
            ['group(root)', 'image-pair(root)', 'group(c)'].filter(has) + '|' + has('group-children(root)')"), format!("{parts}|{}", class.is_empty()));
        eval(&mut tab, "t.skipTransition()");
    }
    frames(&mut tab, 1);
    assert_eq!(eval(&mut tab, "s.className = ''; getComputedStyle(s).viewTransitionName"), "none");
}

#[test]
fn a_scope_in_a_shadow_tree_is_styled_by_that_tree_and_takes_input_outside_its_box() {
    let mut tab = page("<!doctype html><style>body{margin:0}</style><div id=host><template shadowrootmode=open><style>#s{width:60px;height:50px;background:#f00;overflow:hidden}
        #s::view-transition{left:60px;background:#0f0;width:30px}#s::view-transition-group(*){animation-play-state:paused}</style><div id=s></div></template></div>");
    eval(&mut tab, "var root = host.shadowRoot, s = root.getElementById('s'); s.startViewTransition(); 0");
    frames(&mut tab, 3);
    assert_eq!(filled(&tab, LIME), [Rect::new(60., 0., 30., 50.)]);
    assert_eq!(eval(&mut tab, "getComputedStyle(s, '::view-transition-group(root)').width"), "60px");
    assert_eq!(eval(&mut tab, "[[70, 10], [130, 10]].map(p => root.elementFromPoint(...p) === s).join()"), "true,false");
}

#[test]
fn a_replaced_element_can_be_a_scope() {
    let mut tab = page("<!doctype html><style>body{margin:0}.s{display:block;width:60px;height:40px;border:0;background:#ff0;view-transition-name:a}.s::view-transition{background:#0f0}\
        .s::view-transition-group(*){animation-play-state:paused;opacity:0}</style><canvas class=s></canvas><img class=s alt=''><video class=s></video><iframe class=s srcdoc='x'></iframe><embed class=s>");
    frames(&mut tab, 2);
    eval(&mut tab, "var out = []; for (const s of document.querySelectorAll('.s')) s.startViewTransition().ready.then(() => out.push(s.nodeName), e => out.push(s.nodeName + e)); 0");
    frames(&mut tab, 3);
    assert_eq!(eval(&mut tab, "out.join()"), "CANVAS,IMG,VIDEO,IFRAME,EMBED");
    let shown: Vec<f32> = filled(&tab, LIME).iter().map(|r| r.y).collect();
    assert_eq!(shown, [0., 40., 80., 120., 160.]);
}

#[test]
fn script_meets_the_tree_from_the_first_frame_callback() {
    let mut tab = page("<!doctype html><style>html{view-transition-name:none}body{margin:0}#a,#b{width:50px;height:50px}#a{view-transition-name:a;position:relative}.on #a{left:200px}\
        ::view-transition{pointer-events:none}::view-transition-group(*){pointer-events:auto;animation-play-state:paused}</style><div id=a></div><div id=b></div>\
        <iframe id=f srcdoc='<p id=p>x'></iframe>");
    frames(&mut tab, 2);
    eval(&mut tab, "var at = (d, x, y) => { const e = d.elementFromPoint(x, y); return e && (e.id || e.nodeName); };
        document.startViewTransition(() => { document.documentElement.className = 'on';
            requestAnimationFrame(() => { b.style.marginLeft = '60px'; seen = [at(document, 10, 10), at(document, 210, 10), at(document, 10, 60), at(document, 70, 60)].join(); }); }); 0");
    frames(&mut tab, 3);
    // The group is where the box was, the live box takes no input, and `#b` has moved just now.
    assert_eq!(eval(&mut tab, "seen"), "HTML,BODY,BODY,b");
    assert_eq!(eval(&mut tab, "document.activeViewTransition.skipTransition(); var d = f.contentDocument; at(d, 15, 25)"), "p");
    eval(&mut tab, "d.startViewTransition(() => new Promise(() => {})); 0");
    frames(&mut tab, 3);
    assert_eq!(eval(&mut tab, "at(d, 15, 25)"), "HTML", "a document whose update runs takes the input itself");
}

#[test]
fn captured_matrices_come_from_the_scene_and_a_point_shows_nothing() {
    let mut tab = page("<!doctype html><style>body{margin:0}#p,#q{position:absolute;left:0;top:0;width:100px;height:100px;transform-style:preserve-3d;transform:translate(10px,20px)}\
        #a{width:20px;height:20px;transform:translateX(5px);view-transition-name:a;background:#f00}#b{position:absolute;top:200px;width:20px;height:20px;background:#00f;view-transition-name:b}\
        .off{transform:scale(0)}::view-transition-group(*){animation-play-state:paused}</style><div id=p><div id=q><div id=a></div></div></div><div id=b class=off></div>");
    eval(&mut tab, "document.startViewTransition(() => { b.className = ''; b.style.background = '#0f0'; }); 0");
    frames(&mut tab, 3);
    assert_eq!(eval(&mut tab, "getComputedStyle(document.documentElement, '::view-transition-group(a)').transform"), "matrix(1, 0, 0, 1, 25, 40)");
    assert_eq!((filled(&tab, BLUE).len(), filled(&tab, LIME).len()), (0, 1));
}

#[test]
fn animations_that_script_finishes_or_reverses_end_the_transition() {
    for end in ["a.finish()", "a.play(), a.playbackRate = -1"] {
        let mut tab = page("<!doctype html><style>::view-transition-group(*){animation-play-state:paused}</style>x");
        eval(&mut tab, "var out = []; document.startViewTransition().finished.then(() => out.push('end')); 0");
        frames(&mut tab, 6);
        assert_eq!(eval(&mut tab, "out.join()"), "");
        eval(&mut tab, &format!("document.getAnimations().forEach(a => {{ {end} }}); document.body.style.color = 'red'"));
        frames(&mut tab, 6);
        assert_eq!(eval(&mut tab, "out.join()"), "end", "{end}");
    }
}

#[test]
fn an_animation_played_or_reversed_past_its_end_starts_from_the_other_end() {
    let mut tab = page("<!doctype html><style>@keyframes k{to{left:1px}}div{transition:width 100s}</style>
        <p style='animation:k 100s'></p><p style='animation:k 100s infinite'></p><div style='width:1px'></div>");
    frames(&mut tab, 2);
    eval(&mut tab, "var [css, endless] = document.getAnimations(), d = document.querySelector('div'); getComputedStyle(d).width;
        d.style.width = '2px'; var transition = d.getAnimations()[0], script = d.animate({ left: ['0px', '1px'] }, 100000);
        var out = [css, transition, script].map(a => { a.currentTime = 0; a.reverse(); return [a.playState, a.currentTime, a.playbackRate]; });
        for (const a of [css, transition, script]) { a.currentTime = 30000; a.reverse(); out.push(a.currentTime); }
        endless.currentTime = 0; try { endless.reverse(); } catch (e) { out.push(e.name, endless.playbackRate); } 0");
    frames(&mut tab, 2);
    assert_eq!(eval(&mut tab, "out.join() + [css, transition, script].map(a => a.playState)"),
        "running,100000,-1,running,100000,-1,running,100000,-1,30000,30000,30000,InvalidStateError,1running,running,running");
}

#[test]
fn an_update_callback_of_a_window_that_is_gone_is_not_called() {
    let mut tab = page("<!doctype html><iframe id=f srcdoc='<script>function update() { top.ran = 1; }</script>'></iframe>");
    frames(&mut tab, 2);
    eval(&mut tab, "var ran = 0, out = []; var t = document.startViewTransition(f.contentWindow.update); f.remove();
        for (const k of ['updateCallbackDone', 'ready', 'finished']) t[k].then(() => out.push(k), e => out.push(e.name)); 0");
    frames(&mut tab, 3);
    assert_eq!(eval(&mut tab, "ran + out.join()"), "0AbortError,AbortError,AbortError");
}
