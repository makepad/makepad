#![forbid(unsafe_code)]
//! Transition and animation reconciliation: styles that did not change start nothing, and
//! every style change that matters still does.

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

#[test]
fn a_transition_list_that_appears_with_the_change_starts_it() {
    let mut tab = page("<!doctype html><div id=t style='left: 0px'></div>");
    assert_eq!(eval(&mut tab, r#"
        var t = document.getElementById('t'); getComputedStyle(t).left;
        t.style.cssText = 'left: 10px; transition: left 100s linear';
        t.getAnimations().map(a => a.transitionProperty).join()"#), "left");
}

#[test]
fn removing_the_transition_list_cancels_the_running_transition() {
    let mut tab = page("<!doctype html><div id=t style='left: 0px; transition: all 100s linear'></div>");
    assert_eq!(eval(&mut tab, r#"
        var t = document.getElementById('t'); getComputedStyle(t).left;
        t.style.left = '10px';
        var out = [t.getAnimations().length];
        t.style.transition = 'none';
        out.push(t.getAnimations().length);
        out.join()"#), "1,0");
}

#[test]
fn unchanged_elements_start_nothing_and_a_running_transition_survives_other_restyles() {
    let mut tab = page("<!doctype html><style>div{transition:all 100s linear;left:0px;position:relative}</style>\
        <div id=a></div><div id=b></div><div id=c></div><div id=d class=x></div>");
    assert_eq!(eval(&mut tab, r#"
        var [a, b, c, d] = ['a', 'b', 'c', 'd'].map(id => document.getElementById(id));
        getComputedStyle(a).left;
        a.style.left = '10px';
        var first = a.getAnimations()[0];
        b.style.top = '5px'; c.className = 'y'; d.className = 'z';
        [document.getAnimations().length, a.getAnimations()[0] === first, first.playState].join()"#),
        "1,true,running");
}

#[test]
fn starting_style_transitions_run_from_the_starting_value() {
    let mut tab = page("<!doctype html><style>#s{width:100px;transition:width 100s linear}\
        @starting-style{#s{width:10px}}</style><div id=s></div>");
    assert_eq!(eval(&mut tab, r#"
        var s = document.getElementById('s');
        [s.getAnimations().length, parseFloat(getComputedStyle(s).width) < 20].join()"#), "1,true");
}

#[test]
fn display_changes_start_a_transition_only_on_a_rendered_element() {
    let mut tab = page("<!doctype html><style>div{transition:opacity 100s linear}</style>\
        <div id=h style='display:none'></div><div id=v></div>");
    assert_eq!(eval(&mut tab, r#"
        var h = document.getElementById('h'), v = document.getElementById('v');
        getComputedStyle(h).opacity; getComputedStyle(v).opacity;
        h.style.display = 'block'; h.style.opacity = '0';
        v.style.opacity = '0';
        [h.getAnimations().length, v.getAnimations().length].join()"#), "0,1");
}

#[test]
fn script_animations_keep_running_while_other_elements_restyle() {
    let mut tab = page("<!doctype html><style>div{transition:all 100s}</style><div id=a></div><div id=b></div>");
    assert_eq!(eval(&mut tab, r#"
        var a = document.getElementById('a'), b = document.getElementById('b');
        var anim = a.animate([{ left: '0px' }, { left: '100px' }], 100000);
        b.style.top = '5px';
        getComputedStyle(b).top;
        [a.getAnimations()[0] === anim, anim.playState, document.getAnimations().length].join()"#),
        "true,running,1");
}

#[test]
fn pseudo_element_transitions_start_with_their_own_change() {
    let mut tab = page("<!doctype html><style>#t::before{content:'';transition:opacity 100s linear;opacity:1}\
        #t.x::before{opacity:0}</style><div id=t></div><div id=u></div>");
    assert_eq!(eval(&mut tab, r#"
        var t = document.getElementById('t'); getComputedStyle(t, '::before').opacity;
        t.className = 'x';
        document.getElementById('u').style.top = '1px';
        document.getAnimations().map(a => a.transitionProperty).join()"#), "opacity");
}

#[test]
fn animation_events_fire_in_scheduled_time_order() {
    let mut tab = page("<!doctype html><style>@keyframes k { to { margin-left: 100px } }</style>\
        <div id=a style='animation: k 100s 3 paused'></div><div id=b style='animation: k 60s 5 paused'></div>");
    eval(&mut tab, r#"
        var log = [];
        for (const id of ['a', 'b']) document.getElementById(id).addEventListener('animationiteration', () => log.push(id));
        var [x, y] = ['a', 'b'].map(id => document.getElementById(id).getAnimations()[0]);"#);
    tab.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    // One event tells of all the iterations a frame skipped, at the last boundary it crossed.
    eval(&mut tab, "x.currentTime = 250000; y.currentTime = 190000; 0");
    tab.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut tab, "log.join()"), "b,a");
}

#[test]
fn typed_values_survive_infinite_conversions_and_cyclic_unparsed_values() {
    let mut tab = page("<!doctype html><div id=d></div>");
    assert_eq!(eval(&mut tab, r#"
        var inverted = new CSSMathInvert(CSS.number(0)).to('number');
        var unparsed = new CSSUnparsedValue([]);
        unparsed[0] = new CSSVariableReferenceValue('--A', unparsed);
        d.attributeStyleMap.set('width', unparsed);
        [inverted.value, inverted.toString(), String(unparsed)].join()"#), "Infinity,calc(infinity),var(--A,)");
}

#[test]
fn an_element_that_inherits_from_a_transition_starts_none_of_its_own() {
    let mut tab = page("<!doctype html><div id=off style='position:absolute;top:-1000px;left:-1000px;width:1000px;height:1000px'></div>");
    assert_eq!(eval(&mut tab, r#"
        var values = ['pt', 'pc', 'px', 'em', 'ex', 'mm', 'cm', 'in'].flatMap(unit =>
            ['outline-offset', 'outline-width', 'text-underline-offset'].map(p => [p, '1' + unit, '10' + unit]))
            .concat([['outline-color', 'red', 'blue'], ['background-color', 'red', 'blue'], ['opacity', '0', '1']]);
        var sheet = '.box{outline-style:solid}', flush = () => document.body.offsetWidth;
        var boxes = values.map(([p, from, to], i) => {
            sheet += `#f${i} .box{${p}:${from}} #f${i} .box.to{${p}:${to}} #f${i} .how{transition:${p} 2s linear 0s} #f${i} .in{outline-style:solid;${p}:inherit}`;
            var f = document.createElement('div'); f.id = 'f' + i;
            f.innerHTML = '<div class=box><div class=in>Text</div></div>';
            off.append(f);
            return f.querySelectorAll('div');
        });
        document.head.append(Object.assign(document.createElement('style'), {textContent: sheet}));
        var each = (pair, set) => pair.forEach(set);
        boxes.forEach((pair, i) => {
            flush(); each(pair, e => e.classList.add('to')); flush(); getComputedStyle(pair[1]).opacity;
            each(pair, e => e.classList.remove('to')); flush();
            each(pair, e => e.classList.add('how')); flush(); each(pair, e => e.classList.add('to'));
            getComputedStyle(pair[1]).opacity;
        });
        values.filter(([p, , to], i) => boxes[i][0].getAnimations().length !== 1 || boxes[i][1].getAnimations().length !== 0).join()"#), "");
}

#[test]
fn a_new_background_colour_transitions_nothing_else() {
    let mut tab = page("<!doctype html><style>div{transition:all 1000s} .on{background:red;mask:none}</style><div id=d>x</div>");
    assert_eq!(eval(&mut tab, "d.offsetWidth; d.className = 'on'; d.getAnimations().map(a => a.transitionProperty).join()"), "background-color");
}
