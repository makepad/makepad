#![forbid(unsafe_code)]
//! CSS animations and transitions as Web Animations objects.

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

fn page(html: &str) -> PageSession {
    let mut page = PageSession::with_transport(
        Size::new(400., 300.), RuntimeConfig::default(), MockTransport::default(),
    );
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

const STYLE: &str = "<!doctype html><style>@keyframes slide { from { margin-left: 0px } to { margin-left: 100px } }</style>";

#[test]
fn new_css_animations_are_pending_and_script_overrides_style() {
    let mut tab = page(&format!("{STYLE}<div id=a></div>"));
    assert_eq!(eval(&mut tab, r#"
        var a = document.getElementById('a'); a.style.animation = 'slide 100s paused';
        var anim = a.getAnimations()[0];
        var out = [anim.pending, anim.startTime, anim.playState];
        anim.play();
        a.style.animationPlayState = 'running'; getComputedStyle(a).marginLeft;
        a.style.animationPlayState = 'paused';
        out.push(anim.playState);
        anim.effect.updateTiming({duration: 5000});
        a.style.animationDuration = '7s'; a.style.animationDelay = '1s';
        var t = anim.effect.getTiming();
        out.push(t.duration, t.delay, t.easing);
        try { anim.currentTime = null; out.push('no throw') } catch (e) { out.push(e.name) }
        out.join()"#), "true,,paused,running,5000,1000,linear,TypeError");
}

#[test]
fn keyframes_of_css_effects_are_computed() {
    let mut tab = page(&format!("{STYLE}<div id=a></div><div id=t style='left: 0px; transition: left 100s, top 100s'></div>"));
    assert_eq!(eval(&mut tab, r#"
        var a = document.getElementById('a'); a.style.animation = 'slide 100s';
        var keys = f => [f.offset, f.easing, f.composite, f.marginLeft || f.left || f.top].join(' ');
        var t = document.getElementById('t'); getComputedStyle(t).left;
        t.style.left = '100px';
        a.getAnimations()[0].effect.getKeyframes().map(keys)
            .concat(t.getAnimations()[0].effect.getKeyframes().map(keys)).join()"#),
        "0 ease auto 0px,1 ease auto 100px,0 linear auto 0px,1 linear auto 100px");
}

#[test]
fn transitions_sort_by_property_and_stay_queryable_once_done() {
    let mut tab = page("<!doctype html><div id=t style='left: 0px; top: 0px; transition: all 100s linear'></div>");
    assert_eq!(eval(&mut tab, r#"
        var t = document.getElementById('t'); getComputedStyle(t).left;
        t.style.top = '10px'; t.style.left = '10px';
        var list = t.getAnimations();
        var out = list.map(a => a.transitionProperty);
        var left = list[0];
        left.finish(); out.push(getComputedStyle(t).left, left.playState);
        left.play(); out.push(getComputedStyle(t).left, left.playState);
        left.effect = null; out.push(getComputedStyle(t).left, left.playState, left.transitionProperty);
        out.join()"#), "left,top,10px,finished,0px,running,10px,finished,left");
}

#[test]
fn hiding_an_ancestor_cancels_and_events_follow_phase_changes() {
    let mut tab = page(&format!("{STYLE}<div id=p><div id=a></div></div>"));
    eval(&mut tab, r#"
        var p = document.getElementById('p'), a = document.getElementById('a'), seen = [];
        for (const type of ['animationstart', 'animationend', 'animationcancel'])
            a.addEventListener(type, e => seen.push(type + ':' + e.elapsedTime));
        a.style.animation = 'slide 100s 100s paused';
        var anim = a.getAnimations()[0]; 0"#);
    for change in ["anim.currentTime = 150000", "anim.currentTime = 0", "anim.currentTime = 250000", "anim.currentTime = 150000", "p.style.display = 'none'"] {
        eval(&mut tab, change);
        tab.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    }
    assert_eq!(eval(&mut tab, "[anim.playState].concat(seen).join()"),
        "idle,animationstart:0,animationend:0,animationstart:0,animationend:100,animationstart:100,animationcancel:50");
}

#[test]
fn replacing_the_animation_rejects_the_pending_ready_and_a_seek_finishes() {
    let mut tab = page(&format!("{STYLE}<div id=a></div><div id=b></div>"));
    eval(&mut tab, r#"
        var seen = [], a = document.getElementById('a'), b = document.getElementById('b');
        a.style.animation = 'slide 100s';
        a.getAnimations()[0].ready.then(() => seen.push('resolved'), e => seen.push(e.name));
        a.style.animation = 'other 100s'; getComputedStyle(a).animation;
        b.style.animation = 'slide 100s';
        var anim = b.getAnimations()[0];"#);
    let frame = |tab: &mut PageSession| {
        tab.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    };
    frame(&mut tab);
    eval(&mut tab, "anim.finished.then(() => seen.push('finished')); anim.currentTime = 100000");
    frame(&mut tab);
    assert_eq!(eval(&mut tab, "seen.join()"), "AbortError,finished");
}

#[test]
fn currentcolor_borders_do_not_transition_with_the_text_color() {
    let mut tab = page("<!doctype html><div id=t style='color: red; border-style: solid; transition: all 100s'></div>");
    assert_eq!(eval(&mut tab, r#"
        var t = document.getElementById('t'); getComputedStyle(t).color;
        t.style.color = 'blue';
        t.getAnimations().map(a => a.transitionProperty).filter(p => p !== 'outline-color').join()"#), "color");
}

#[test]
fn motion_events_report_prototype_attributes_and_their_animation() {
    let mut tab = page(&format!("{STYLE}<div id=a></div>"));
    eval(&mut tab, r#"
        var seen = [], a = document.getElementById('a');
        a.addEventListener('animationstart', e => seen.push(e.animationName, e.elapsedTime,
            Object.hasOwn(e, 'animationName'), e.animation === a.getAnimations()[0]));
        a.style.animation = 'slide 100s';"#);
    tab.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut tab, r#"
        var made = new TransitionEvent('x', {propertyName: 'left'});
        var out = [made.propertyName, made.elapsedTime, made.animation];
        try { new AnimationEvent('x', {elapsedTime: NaN}) } catch (e) { out.push(e.name) }
        seen.concat(out).join()"#), "slide,0,false,true,left,0,,TypeError");
}

#[test]
fn an_explicit_inherit_follows_the_parent_transition() {
    let mut tab = page("<!doctype html><style>\
        #p,#c,#set{transition:background-color 100s linear;background-color:rgb(0,0,0)}\
        #p.to,#p.to #set{background-color:rgb(100,0,0)}#c{background-color:inherit}\
        #l,#k{transition:line-height 100s linear;line-height:10px}#l.to{line-height:30px}#k{line-height:inherit}\
        </style><div id=p><div id=c></div><div id=set></div></div><div id=l><div id=k></div></div>");
    assert_eq!(eval(&mut tab, r#"
        var [p, c, set, l, k] = ['p', 'c', 'set', 'l', 'k'].map(id => document.getElementById(id));
        getComputedStyle(k).lineHeight;
        p.className = l.className = 'to';
        getComputedStyle(k).lineHeight;
        [p, c, set, l, k].map(e => e.getAnimations().length).join()"#), "1,0,1,1,0");
    tab.advance_time(Duration::from_millis(50_000), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut tab, r#"
        var s = e => getComputedStyle(e), mid = parseFloat(s(k).lineHeight);
        [s(c).backgroundColor === s(p).backgroundColor, s(k).lineHeight === s(l).lineHeight, mid > 19 && mid < 22].join()"#),
        "true,true,true");
}

#[test]
fn animated_font_values_keep_other_effects_and_resolve_relative_units() {
    let mut tab = page("<!doctype html><style>@keyframes grow { from, to { font-size: 30px; margin-left: 7px } }\
        #c { width: 2em; }</style><div id=a style='font-size: 10px; line-height: 10px; background-color: rgb(0, 0, 0);\
        transition: line-height 100s linear, background-color 100s linear'></div><div id=p style='font-size: 10px'><div id=c></div></div>");
    assert_eq!(eval(&mut tab, r#"
        var a = document.getElementById('a'), p = document.getElementById('p'), c = document.getElementById('c');
        getComputedStyle(a).lineHeight;
        a.style.lineHeight = '30px'; a.style.backgroundColor = 'rgb(100, 100, 100)';
        a.getAnimations().forEach(t => { t.pause(); t.currentTime = 50000; });
        var s = getComputedStyle(a);
        var out = [s.lineHeight, s.backgroundColor];
        p.style.animation = 'grow 100s paused';
        out.push(getComputedStyle(p).marginLeft, getComputedStyle(c).width);
        out.join('|')"#), "20px|rgb(50, 50, 50)|7px|60px");
}

#[test]
fn current_color_outlines_do_not_transition_with_the_text_color() {
    let mut tab = page("<!doctype html><div id=t style='color: rgb(0, 0, 0); outline-style: solid; transition: all 100s'></div>");
    assert_eq!(eval(&mut tab, r#"
        var t = document.getElementById('t'); getComputedStyle(t).outlineColor;
        t.style.color = 'rgb(9, 9, 9)';
        t.getAnimations().map(a => a.transitionProperty).join()"#), "color");
}

#[test]
fn em_values_following_a_transitioning_font_size_start_no_transition() {
    let mut tab = page("<!doctype html><div id=p style='font-size: 10px; transition: font-size 100s linear'>\
        <div><div id=c style='margin-left: 2em; transition: margin-left 100s linear'></div></div></div>");
    assert_eq!(eval(&mut tab, r#"
        var p = document.getElementById('p'), c = document.getElementById('c');
        getComputedStyle(c).marginLeft;
        p.style.fontSize = '30px';
        getComputedStyle(c).marginLeft;
        p.getAnimations()[0].pause(); p.getAnimations()[0].currentTime = 50000;
        [c.getAnimations().length, getComputedStyle(c).marginLeft].join()"#), "0,40px");
}

#[test]
fn a_style_change_that_cancels_a_pending_effect_rejects_its_ready_promise() {
    let mut tab = page("<!doctype html><style>@keyframes abc { to { left: 1px } }</style><div id=a></div><div id=b></div>");
    tab.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    // The second cancellation happens in the microtask of the first one's rejection.
    eval(&mut tab, r#"
        var seen = [], a = document.getElementById('a'), b = document.getElementById('b');
        a.style.animation = 'abc 100s';
        a.getAnimations()[0].ready.then(() => seen.push('resolved'), e => {
            seen.push(e.name);
            b.style.marginLeft = '0px'; getComputedStyle(b).marginLeft;
            b.style.transition = 'margin-left 100s'; b.style.marginLeft = '100px'; getComputedStyle(b).marginLeft;
            b.getAnimations()[0].ready.then(() => seen.push('resolved'), e => seen.push(e.name));
            b.style.marginLeft = 'auto'; getComputedStyle(b).marginLeft;
        });
        a.style.animation = 'def 100s'; getComputedStyle(a).animation;"#);
    for _ in 0..3 {
        tab.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    }
    assert_eq!(eval(&mut tab, "seen.join()"), "AbortError,AbortError");
}
