#![forbid(unsafe_code)]
//! The values animations and transitions show between their keyframes, and how scripts read them.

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
    // From here on only `advance_time` moves the clock.
    page.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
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

/// A page whose `at(frames, time, timing)` reads `property` of `#t` inside a 1 s animation.
fn sampler(property: &str, style: &str) -> PageSession {
    let mut tab = page(&format!("<!doctype html><div id=t style='{style}'></div>"));
    eval(&mut tab, &format!(r#"
        var t = document.getElementById('t'), key = '{property}';
        var at = (frames, time, timing) => {{
            var a = t.animate(frames.map(f => typeof f === 'string' ? {{[key]: f}} : f), {{duration: 1000, fill: 'both', ...timing}});
            a.pause(); a.currentTime = time;
            var shown = getComputedStyle(t)[key];
            a.cancel();
            return shown;
        }}; 0"#));
    tab
}

#[test]
fn an_effect_easing_moves_the_whole_iteration_before_the_keyframes_ease() {
    let mut tab = sampler("left", "position: absolute");
    // Each keyframe interval sees the eased progress, also past its ends.
    assert_eq!(eval(&mut tab, r#"
        var over = {easing: 'cubic-bezier(0, 1.5, 1, 1.5)'}, under = {easing: 'cubic-bezier(0, -0.5, 1, -0.5)'};
        var steps = e => [{left: '0px', easing: e}, {left: '100px'}];
        [at(steps('step-start'), 230, over), at(steps('step-start'), 250, over), at(steps('step-end'), 250, over),
            at(steps('step-start'), 750, under), at(steps('step-end'), 750, under), at(steps('step-start'), 1000, over)].join()"#),
        "100px,200px,100px,0px,-100px,100px");
    // The easing covers the iteration, not each keyframe interval.
    assert_eq!(eval(&mut tab, "[at(['0px', '100px', '200px'], 500, {easing: 'steps(1, start)'}), at(['0px', '100px', '200px'], 750, {easing: 'steps(2)'})].join()"),
        "200px,100px");
    assert_eq!(eval(&mut tab, r#"
        var late = [{left: '0px', offset: 0}, {left: '10px', offset: 0}, {left: '60px', offset: 1}, {left: '100px', offset: 1}];
        [at(late, 750, under), at(late, 250, over), at(late, 0), at(late, 1000)].join()"#), "0px,100px,10px,100px");
}

#[test]
fn updating_the_easing_of_a_css_animation_keeps_its_timing_function() {
    let mut tab = page("<!doctype html><style>@keyframes k { from { left: 0px } to { left: 100px } }
        #t { position: absolute; animation: k 1s steps(2) both paused }</style><div id=t></div>");
    assert_eq!(eval(&mut tab, r#"
        var t = document.getElementById('t'), a = t.getAnimations()[0], left = () => getComputedStyle(t).left;
        a.currentTime = 600;
        var seen = [a.effect.getTiming().easing, left()];
        a.effect.updateTiming({easing: 'steps(4, start)'});
        seen.push(a.effect.getTiming().easing, a.effect.getComputedTiming().progress, left());
        t.style.animationTimingFunction = 'linear';
        seen.push(a.effect.getTiming().easing, left());
        seen.join()"#), "linear,50px,steps(4, start),0.75,50px,steps(4, start),75px");
}

#[test]
fn shapes_mix_command_by_command_and_keyword_radii_flip() {
    let mut tab = sampler("shapeOutside", "");
    assert_eq!(eval(&mut tab, r#"at(['shape(from 5px 5px, hline to 5px, vline to -5px, close)', 'path("M 15 15 H 25 V -15 Z")'], 500)"#),
        "shape(from 10px 10px, hline to 15px, vline to -10px, close)");
    assert_eq!(eval(&mut tab, r#"at(['path("M 5 5 s 0 80 10 10 t 30 20")', 'shape(from 15px 15px, smooth by 20px 0px with 10px 60px, smooth by 20px 30px)'], 500)"#),
        "shape(from 10px 10px, smooth by 15px 5px with 5px 70px, smooth by 25px 25px)");
    assert_eq!(eval(&mut tab, "var f = ['circle(farthest-side at 25px 75%)', 'circle(farthest-side at 50px 50%)']; [at(f, 250), at(f, 750)].join(' ')"),
        "circle(farthest-side at 25px 75%) circle(farthest-side at 50px 50%)");
    assert_eq!(eval(&mut tab, "key = 'shapeMargin'; at(['100px', '20%'], 750)"), "calc(15% + 25px)");
    assert_eq!(eval(&mut tab, "key = 'offsetPath'; at(['inset(5px calc(150% - 5px) 0px 0px)', 'inset(10px calc(0% - 10px) 0px 0px)'], 1000)"),
        "inset(10px calc(0% - 10px) 0px 0px)");
}

#[test]
fn values_kept_beside_the_typed_style_animate_too() {
    let mut tab = sampler("cursor", "outline-style: solid; font-size: 20px");
    assert_eq!(eval(&mut tab, "[at(['default', 'none'], 400), at(['default', 'none'], 600), at(['grab', 'pointer'], 600)].join()"), "default,none,pointer");
    assert_eq!(eval(&mut tab, "key = 'outlineOffset'; [at(['0px', '10px'], 250), at(['0px', '-10px'], 250), at(['0px', '-1px'], 500), at(['5px', '-5px'], 500), at(['inset', '10px'], 250), at(['inset', '10px'], 750)].join()"),
        "2px,-2px,-1px,0px,inset,10px");
    assert_eq!(eval(&mut tab, "key = 'wordSpacing'; [at(['20%', '60%'], 250), at(['20%', '10px'], 500), at(['10px', '20px'], 500)].join()"),
        "30%,calc(10% + 5px),15px");
}

#[test]
fn transform_lists_pair_up_function_by_function() {
    let mut tab = sampler("transform", "");
    assert_eq!(eval(&mut tab, "at(['matrix(1,0,0,1,0,0) rotate(0deg)', 'matrix(2,0,0,2,0,0) rotate(360deg)'], 500)"), "matrix(-1.5, 0, 0, -1.5, 0, 0)");
    assert_eq!(eval(&mut tab, "at(['translateZ(10px) rotate(0deg)', 'translateX(10px) rotate(360deg)'], 500)"),
        "matrix3d(-1, 0, 0, 0, 0, -1, 0, 0, 0, 0, 1, 0, 5, 0, 5, 1)");
    assert_eq!(eval(&mut tab, "at(['translate3d(0px, 0px, 0px) rotate(0deg)', 'translate(10px) rotate(360deg)'], 500)"), "matrix(-1, 0, 0, -1, 5, 0)");
}

#[test]
fn scripts_read_a_sampled_transform_in_the_functions_of_its_keyframes() {
    let mut tab = page("<!doctype html><style>@keyframes k { from { transform: rotateX(0deg) } to { transform: rotateX(90deg) } }</style><div id=t></div>");
    eval(&mut tab, r#"
        var t = document.getElementById('t');
        var halfway = (from, to, options) => {
            var a = t.animate({transform: [from, to]}, {duration: 2000, ...options});
            a.pause(); a.currentTime = 1000;
            var map = t.computedStyleMap().get('transform').toString();
            a.commitStyles(); a.cancel();
            var inline = t.style.transform; t.removeAttribute('style');
            return inline + ' | ' + map;
        }; 0"#);
    for (from, to, text) in [
        ("translateX(0px)", "translateX(50px)", "translateX(25px) | translate(25px, 0px)"),
        ("translateY(0%)", "translateX(50%)", "translate(25%) | translate(25%, 0px)"),
        ("translateX(50px)", "translateZ(50px)", "translate3d(25px, 0px, 25px) | translate3d(25px, 0px, 25px)"),
        ("rotate(0deg)", "rotateZ(90deg)", "rotate3d(0, 0, 1, 45deg) | rotate3d(0, 0, 1, 45deg)"),
        ("scaleX(2)", "scaleY(3)", "scale(1.5, 2) | scale(1.5, 2)"),
        ("skewX(0deg)", "skew(60deg)", "skew(30deg) | skew(30deg)"),
        ("perspective(10px)", "perspective(none)", "perspective(20px) | perspective(20px)"),
    ] {
        assert_eq!(eval(&mut tab, &format!("halfway('{from}', '{to}')")), text, "{from} to {to}");
    }
    assert_eq!(eval(&mut tab, "halfway('translateX(0px)', 'translateX(50px)', {composite: 'add'})"), "matrix(1, 0, 0, 1, 25, 0) | translate(25px, 0px)");
    assert_eq!(eval(&mut tab, "t.style.animation = 'k 2s linear paused -1s'; t.computedStyleMap().get('transform').toString()"), "rotate3d(1, 0, 0, 45deg)");
}

#[test]
fn keyframes_follow_the_size_of_the_query_container() {
    let mut tab = page("<!doctype html><style>@keyframes k { from { left: 20cqw } to { left: 40cqw } }
        #c { container-type: size; width: 200px; height: 100px } #c > * { position: absolute }
        #a, #a::before { animation: k 10s linear -5s paused } #a::before { content: 'x'; position: absolute }</style>
        <div id=c><div id=a></div><div id=b></div></div>");
    assert_eq!(eval(&mut tab, r#"
        var [a, b, c] = ['a', 'b', 'c'].map(id => document.getElementById(id));
        var script = b.animate({left: ['20cqh', '40cqh']}, 10000);
        script.pause(); script.currentTime = 5000;
        var seen = () => [getComputedStyle(a).left, getComputedStyle(a, '::before').left, getComputedStyle(b).left].join(' ');
        var out = [seen()];
        c.style.width = c.style.height = '300px'; out.push(seen());
        c.style = ''; out.push(seen());
        out.join()"#), "60px 60px 30px,90px 90px 90px,60px 60px 30px");
}

#[test]
fn keyframes_group_by_offset_easing_and_composite() {
    let mut tab = page("<!doctype html><style>
        @keyframes merged { from { top: 1px; animation-timing-function: step-end } to { top: 2px; left: 4px }
            from { left: 3px; animation-timing-function: linear } from { bottom: 5px; animation-timing-function: steps(1) } }
        @keyframes timed { from, to { animation-timing-function: linear } 50% { left: 10px } }
        @keyframes named { from { transform: translate(var(--x), 0) } to { --unused: 1 } }
        @keyframes vars { from { left: 0px; animation-timing-function: var(--ease) } to { left: 100px } }
        #t { position: relative; --x: 100px; --ease: step-end }</style><div id=t></div>");
    eval(&mut tab, r#"
        var t = document.getElementById('t');
        var frames = animation => {
            t.style.animation = animation;
            return t.getAnimations()[0].effect.getKeyframes().map(({offset, easing, composite, computedOffset, ...values}) =>
                [offset, easing, composite, ...Object.keys(values).sort().map(k => k + '=' + values[k])].join(' ')).join(' | ');
        }; 0"#);
    assert_eq!(eval(&mut tab, "frames('merged 1s')"),
        "0 steps(1) auto bottom=5px top=1px | 0 linear auto left=3px | 1 ease auto bottom=auto left=4px top=2px");
    assert_eq!(eval(&mut tab, "frames('timed 1s')"),
        "0 linear auto | 0 ease replace left=auto | 0.5 ease auto left=10px | 1 linear auto | 1 ease replace left=auto");
    assert_eq!(eval(&mut tab, "frames('named 1s')"), "0 ease auto transform=translate(100px) | 1 ease auto transform=none");
    assert_eq!(eval(&mut tab, "frames('vars 1s linear')"), "0 linear auto left=0px | 1 linear auto left=100px");
    // Each property eases as the keyframe that declares it says.
    assert_eq!(eval(&mut tab, "t.style.animation = 'merged 1s -0.5s paused'; [getComputedStyle(t).top, getComputedStyle(t).left].join()"), "1px,3.5px");
}

#[test]
fn keyframe_properties_override_each_other_by_priority() {
    let mut tab = page("<!doctype html><div id=t style='--all: 20px'></div>");
    eval(&mut tab, r#"
        var t = document.getElementById('t');
        var shown = (frames, ...names) => {
            const run = t.animate(frames, {duration: 1000, easing: 'step-start'}), style = getComputedStyle(t);
            const text = names.map(n => style[n]).join();
            run.cancel();
            return text;
        }; 0"#);
    assert_eq!(eval(&mut tab, "shown([{}, {height: '9px', blockSize: '1px'}], 'height')"), "9px");
    assert_eq!(eval(&mut tab, "shown({marginInlineStart: '10px', margin: 'var(--all)'}, 'marginLeft', 'marginRight')"), "10px,20px");
    assert_eq!(eval(&mut tab, "shown({margin: '20px', marginInline: '10px', marginLeft: '5px'}, 'marginLeft', 'marginRight')"), "5px,20px");
    assert_eq!(eval(&mut tab, "shown({borderTop: '1px solid', borderWidth: '3px', borderStyle: 'solid'}, 'borderTopWidth', 'borderLeftWidth')"), "1px,3px");
    assert_eq!(eval(&mut tab, "['writingMode', 'direction'].map(p => t.animate({[p]: 'vertical-rl'}, 1).effect.getKeyframes().length).join()"), "0,0");
}

#[test]
fn elements_inherit_what_an_effect_above_them_shows() {
    let mut tab = page("<!doctype html><style>@keyframes k { to { visibility: hidden; letter-spacing: 8px; cursor: wait } }
        #t { letter-spacing: 0px; animation: k 1s linear paused both } #c { display: contents } #own { visibility: visible; letter-spacing: inherit; font: inherit }</style>
        <div id=t><section id=c><p id=d></p></section><p id=own></p></div>");
    eval(&mut tab, r#"
        var [t, c, d, own] = ['t', 'c', 'd', 'own'].map(id => document.getElementById(id)), run = t.getAnimations()[0];
        var shown = e => { const s = getComputedStyle(e); return [s.visibility, s.letterSpacing, s.cursor].join(' '); };
        var at = time => { run.currentTime = time; return [t, d, own].map(shown).join(); }; 0"#);
    assert_eq!(eval(&mut tab, "at(250)"), ["visible 2px auto"; 3].join(","));
    assert_eq!(eval(&mut tab, "at(1000)"), "hidden 8px wait,hidden 8px wait,visible 8px wait");
    // What a restyle changes below the effect counts at once.
    assert_eq!(eval(&mut tab, "d.style.visibility = 'visible'; own.style.letterSpacing = '0px'; [d, own].map(shown).join()"), "visible 8px wait,visible normal wait");
    assert_eq!(eval(&mut tab, "run.cancel(); [d, own].map(shown).join()"), "visible normal auto,visible normal auto");
}

#[test]
fn colors_follow_an_animated_color_scheme() {
    let mut tab = page("<!doctype html><style>@property --ink { syntax: '<color>'; inherits: false; initial-value: black }
        @keyframes k { 50% { color-scheme: dark } }
        #t { color-scheme: light; --ink: light-dark(red, lime); color: light-dark(blue, teal); animation: k 1s linear paused }</style>
        <div id=t><p id=c></p></div>");
    eval(&mut tab, r#"
        var [t, c] = ['t', 'c'].map(id => document.getElementById(id));
        var at = time => { t.getAnimations()[0].currentTime = time;
            return [getComputedStyle(t).getPropertyValue('--ink'), getComputedStyle(t).color, getComputedStyle(c).color].join('|'); }; 0"#);
    let (light, dark) = ("rgb(255, 0, 0)|rgb(0, 0, 255)|rgb(0, 0, 255)", "rgb(0, 255, 0)|rgb(0, 128, 128)|rgb(0, 128, 128)");
    assert_eq!([0, 400, 900].map(|time| eval(&mut tab, &format!("at({time})"))), [light, dark, light]);
}

/// Runs `script` and a frame; the events `told()` since.
fn turn(tab: &mut PageSession, script: &str) -> String {
    eval(tab, &format!("{script}; 0"));
    tab.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(tab, "told()")
}

#[test]
fn events_tell_of_the_phase_changes_between_frames() {
    let mut tab = page("<!doctype html><style>@keyframes k { to { left: 9px } } @keyframes l { to { top: 9px } }
        div { position: relative; left: 0px }</style><div id=a></div><div id=t style='transition: left 100s 100s'></div>");
    eval(&mut tab, r#"
        var [a, t] = ['a', 't'].map(id => document.getElementById(id)), log = [];
        for (const on of ['start', 'iteration', 'end', 'cancel']) a.addEventListener('animation' + on, e => log.push(on + ' ' + e.animationName + ' ' + e.elapsedTime));
        for (const on of ['run', 'start', 'end', 'cancel']) t.addEventListener('transition' + on, e => log.push(on + ' ' + e.elapsedTime));
        var told = () => log.splice(0).join(); 0"#);
    turn(&mut tab, "a.style.animation = 'k 100s 100s 3 paused'; var run = a.getAnimations()[0]");
    assert_eq!(turn(&mut tab, "run.currentTime = 150000; getComputedStyle(a).left; run.currentTime = 50000"), "");
    assert_eq!(turn(&mut tab, "run.currentTime = 150000"), "start k 0");
    assert_eq!(turn(&mut tab, "run.currentTime = 350000"), "iteration k 200");
    assert_eq!(turn(&mut tab, "run.currentTime = 250000"), "iteration k 200");
    assert_eq!(turn(&mut tab, "run.currentTime = 400000"), "end k 300");
    assert_eq!(turn(&mut tab, "run.currentTime = 250000; run.cancel(); run.play(); run.cancel()"), "");
    turn(&mut tab, "a.style.animation = 'none'");
    turn(&mut tab, "a.style.animation = 'k 100s, l 100s'");
    assert_eq!(turn(&mut tab, "a.style.animation = 'none'").replace(" 0.016", ""), "cancel k,cancel l");

    // An animation its element no longer names runs again when script plays it, after the others.
    // With no owning element it has no animation events.
    assert_eq!(turn(&mut tab, "a.style.animation = 'l 100s'; var bound = a.getAnimations()[0]; run.play(); run.currentTime = 150000"), "start l 0");
    assert_eq!(eval(&mut tab, "[...document.getAnimations()].map(x => [x === run, x === bound, x.playState].join(' ')).join()"),
        "false true running,true false running");
    assert_eq!(turn(&mut tab, "run.cancel()"), "");
    assert_eq!(eval(&mut tab, "[document.getAnimations().length, run.animationName, run.playState].join()"), "1,k,idle");

    turn(&mut tab, "getComputedStyle(t).left; t.style.left = '5px'; var move = t.getAnimations()[0]");
    assert_eq!(turn(&mut tab, "move.cancel(); move.play()"), "cancel 0,run 0");
    assert_eq!(turn(&mut tab, "move.currentTime = 300000; getComputedStyle(t).left; move.currentTime = 150000"), "start 0");
}

#[test]
fn skipped_contents_tell_of_their_animations_once_they_show() {
    let mut tab = page("<!doctype html><style>@keyframes k { to { opacity: 0 } }</style><div id=c><p id=t style='animation: k 100s linear 2'></p></div>");
    eval(&mut tab, r#"
        var [c, t] = ['c', 't'].map(id => document.getElementById(id)), log = [], run = t.getAnimations()[0];
        for (const on of ['iteration', 'end']) t.addEventListener('animation' + on, () => log.push(on));
        run.finished.then(() => log.push('finished'));
        var told = () => log.splice(0).join(); 0"#);
    turn(&mut tab, "c.style.contentVisibility = 'hidden'");
    assert_eq!(turn(&mut tab, "run.currentTime = 150000; log.push(getComputedStyle(t).opacity)"), "0.5");
    assert_eq!(turn(&mut tab, "c.style.contentVisibility = 'visible'"), "iteration");
    turn(&mut tab, "c.style.contentVisibility = 'hidden'; run.currentTime = 199999");
    assert_eq!(turn(&mut tab, ""), "");
    assert_eq!(turn(&mut tab, "c.style.contentVisibility = 'visible'"), "finished,end");
}

#[test]
fn a_box_that_leaves_shows_its_exit_animation_and_ends_what_is_left() {
    let mut tab = page("<!doctype html><style>@keyframes out { from { display: block; left: 0px } to { display: block; left: 8px } }
        div { position: relative } .out { display: none; animation: out 1s linear }
        #b { transition: display 1s allow-discrete, opacity 100s } #b.gone { display: none; opacity: 0 }</style>
        <div id=a></div><div id=b><p id=c style='transition: left 100s; left: 0px'></p></div>");
    eval(&mut tab, r#"
        var [a, b, c] = ['a', 'b', 'c'].map(id => document.getElementById(id)), log = [];
        for (const type of ['animationend', 'animationcancel', 'transitionend', 'transitioncancel'])
            document.addEventListener(type, e => log.push(type + ' ' + (e.animationName || e.propertyName)));
        getComputedStyle(c).left; c.style.left = '9px'; 0"#);
    tab.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut tab, r#"a.className = 'out'; b.className = 'gone';
        var [leave] = a.getAnimations(), [hide, fade] = b.getAnimations(); 0"#);
    tab.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut tab, "leave.currentTime = 500; [getComputedStyle(a).display, getComputedStyle(a).left, getComputedStyle(b).display].join()"), "block,4px,block");
    assert_eq!(eval(&mut tab, r#"leave.currentTime = hide.currentTime = 1000;
        [getComputedStyle(a).display, getComputedStyle(b).display, getComputedStyle(b).opacity, leave.playState, hide.playState, fade.playState].join()"#),
        "none,none,0,finished,finished,idle");
    tab.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut tab, "log.sort().join()"), "animationend out,transitioncancel left,transitioncancel opacity,transitionend display");
}

#[test]
fn an_element_that_moves_to_another_parent_starts_over() {
    let mut tab = page("<!doctype html><style>@keyframes k { to { top: 9px } } p { position: relative; left: 10px }</style>
        <div id=p><p id=t style='transition: left 10s -5s linear'></p><section id=s><p id=a style='animation: k 1s paused'></p></section></div><div id=q></div>");
    eval(&mut tab, r#"
        var [p, q, t, s, a] = [...'pqtsa'].map(id => document.getElementById(id)), log = [];
        for (const type of ['transitionrun', 'transitioncancel', 'animationstart', 'animationcancel']) document.addEventListener(type, e => log.push(type));
        getComputedStyle(t).left; t.style.left = '20px'; var move = t.getAnimations()[0], top1 = a.getAnimations()[0]; 0"#);
    tab.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut tab, r#"
        var told = log.splice(0).join(), mid = parseFloat(getComputedStyle(t).left);
        q.append(t, s);
        [told, mid > 10 && mid < 20, getComputedStyle(t).left, move.playState, t.getAnimations().length, top1.playState, a.getAnimations().length, a.getAnimations()[0] === top1, log.length].join()"#),
        "transitionrun,true,20px,idle,0,idle,1,false,0");
    tab.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut tab, "log.sort().join()"), "animationcancel,animationstart,transitioncancel");
}

#[test]
fn a_css_effect_shows_on_the_target_script_gives_it() {
    let mut tab = page("<!doctype html><style>@keyframes a { from, to { color: red; opacity: .5 } } @keyframes b { from, to { color: lime } }
        @property --n { syntax: '<number>'; inherits: true; initial-value: 0 } @keyframes n { from, to { --n: 4 } }</style>
        <p id=owner style='animation: a 100s paused, b 100s paused, n 100s paused; color: black'></p><div id=t style='color: blue'><i id=i></i></div>");
    eval(&mut tab, r#"
        var [owner, t, i] = ['owner', 't', 'i'].map(id => document.getElementById(id)), runs = owner.getAnimations();
        var at = e => { const s = getComputedStyle(e); return [s.color, s.opacity, s.getPropertyValue('--n')].join('|'); };
        var all = () => [owner, t, i].map(at).join(); 0"#);
    let (own, lime) = ("rgb(0, 0, 0)|1|0", "rgb(0, 255, 0)|0.5|4,rgb(0, 255, 0)|1|4");
    assert_eq!(eval(&mut tab, "for (const r of runs) r.effect.target = t; all()"), format!("{own},{lime}"));
    assert_eq!(eval(&mut tab, "[owner, t].map(e => e.getAnimations().length).join()"), "0,3");
    // What ends with the owner's style ends on the target.
    assert_eq!(eval(&mut tab, "owner.style.animationName = 'a'; all()"), format!("{own},rgb(255, 0, 0)|0.5|0,rgb(255, 0, 0)|1|0"));
    assert_eq!(eval(&mut tab, "runs[0].effect.target = null; all()"), format!("{own},rgb(0, 0, 255)|1|0,rgb(0, 0, 255)|1|0"));
    assert_eq!(eval(&mut tab, "runs[0].effect.target = owner; at(owner)"), "rgb(255, 0, 0)|0.5|0");
    // So do transitions, the later one on top, and script animations.
    assert_eq!(eval(&mut tab, r#"
        owner.style.cssText = 'transition: opacity 100s, color 100s; color: black'; at(owner);
        owner.style.opacity = 0; owner.style.color = 'white';
        for (const [n, r] of owner.getAnimations().entries()) { r.effect.setKeyframes({ color: Array(2).fill(['red', 'lime'][n]) }); r.effect.target = t; }
        const both = at(t); owner.style.transitionProperty = 'color'; const one = at(t); owner.style.transitionProperty = 'none';
        const script = i.animate({ opacity: [.25, .25] }, 1000), was = at(t); script.effect.target = t;
        [both, one, was, at(t), at(i)].join()"#),
        "rgb(0, 255, 0)|1|0,rgb(255, 0, 0)|1|0,rgb(0, 0, 255)|1|0,rgb(0, 0, 255)|0.25|0,rgb(0, 0, 255)|1|0");
}

#[test]
fn keyframes_resolve_against_a_target_in_another_document() {
    let mut tab = page("<!doctype html><style>@keyframes k { to { background-color: currentcolor } }</style>
        <p id=owner style='animation: k 100s; color: blue'></p><iframe id=f srcdoc=\"<p id=t style='color: lime'></p>\"></iframe>");
    tab.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut tab, r#"
        var [owner, f] = ['owner', 'f'].map(id => document.getElementById(id)), t = f.contentDocument.getElementById('t');
        var effect = owner.getAnimations()[0].effect, end = () => effect.getKeyframes()[1].backgroundColor; 0"#);
    assert_eq!(eval(&mut tab, "const before = end(); effect.target = t; const after = end(); t.style.color = 'red'; [before, after, end(), getComputedStyle(t).backgroundColor].join()"),
        "rgb(0, 0, 255),rgb(0, 255, 0),rgb(255, 0, 0),rgba(0, 0, 0, 0)");
}

#[test]
fn an_animation_played_after_its_style_canceled_it_has_new_promises() {
    let mut tab = page("<!doctype html><style>@keyframes k { to { opacity: 0 } } .k { animation: k 1s }</style><p id=t class=k></p>");
    eval(&mut tab, r#"
        var t = document.getElementById('t'), run = t.getAnimations()[0], log = [], told = () => log.splice(0).join();
        run.oncancel = () => log.push('cancel');
        run.finished.then(() => log.push('finished'), e => log.push(e.name)); 0"#);
    assert_eq!(turn(&mut tab, "t.className = ''; t.getAnimations(); run.finished.then(() => log.push('again'), e => log.push('lost')); run.play()"), "AbortError,cancel");
    assert_eq!(turn(&mut tab, "run.currentTime = 999") + &turn(&mut tab, ""), "again");
}

#[test]
fn a_seek_shows_with_the_next_style_update() {
    let mut tab = page("<!doctype html><style>p { transition: display 1s allow-discrete, opacity 1s } .off { display: none; opacity: 0 }</style><p id=t></p>");
    assert_eq!(turn(&mut tab, r#"
        var t = document.getElementById('t'), log = [], told = () => log.splice(0).join();
        t.className = 'off';
        var [display, opacity] = t.getAnimations(); log.push(display.transitionProperty)"#), "display");
    // Until then the sibling runs, so that the promise it gives now is the one that is rejected.
    assert_eq!(turn(&mut tab, r#"
        display.currentTime = 1000;
        opacity.finished.then(() => log.push('finished'), e => log.push(e.name));
        log.push(getComputedStyle(t).display);
        display.finished.then(() => log.push('gone'))"#), "none,gone,AbortError");
}

#[test]
fn registered_transforms_of_different_functions_mix_as_matrices() {
    let mut tab = page("<!doctype html><p id=t></p>");
    let mix = |tab: &mut PageSession, frames: &str| eval(tab, &format!(r#"
        try {{ CSS.registerProperty({{ name: '--t', syntax: '<transform-list>', inherits: false, initialValue: 'scale(1)' }}); }} catch (e) {{}}
        var run = document.getElementById('t').animate({{ '--t': {frames} }}, 1000); run.pause(); run.currentTime = 500;
        var shown = getComputedStyle(document.getElementById('t')).getPropertyValue('--t'); run.cancel(); shown"#));
    assert_eq!(mix(&mut tab, "['translateZ(100px)', 'scale(4)']"), "matrix3d(2.5, 0, 0, 0, 0, 2.5, 0, 0, 0, 0, 1, 0, 0, 0, 50, 1)");
    // Functions that pair up stay themselves, and the rest is one matrix.
    assert_eq!(mix(&mut tab, "['rotate(10deg) translateX(20px)', 'rotate(30deg) scale(3)']"), "rotate(20deg) matrix(2, 0, 0, 2, 10, 0)");
    assert_eq!(mix(&mut tab, "['translateX(20px)', 'translateX(40px) scale(3)']"), "translateX(30px) scale(2)");
    // A percentage waits for the size of the box.
    assert_eq!(mix(&mut tab, "['translateX(50%)', 'scale(3)']"), "scale(3)");
}

#[test]
fn keywords_in_keyframes_of_registered_properties_interpolate() {
    let mut tab = page(r#"<!doctype html><style>
        @property --x { syntax: "<length>"; inherits: false; initial-value: 4px }
        @keyframes k { from { --x: inherit } to { --x: 300px } }
        #up { --x: 100px } #t { animation: k 100s -50s linear paused }</style><div id=up><p id=t></p></div>"#);
    let shown = "getComputedStyle(document.getElementById('t')).getPropertyValue('--x')";
    assert_eq!(eval(&mut tab, shown), "200px");
    assert_eq!(eval(&mut tab, &format!("document.getElementById('up').style.setProperty('--x', '200px'); {shown}")), "250px");
    assert_eq!(eval(&mut tab, &format!(r#"
        var t = document.getElementById('t'), frames = v => {{ t.getAnimations().forEach(a => a.cancel());
            var run = t.animate({{ '--x': [v, '10px'] }}, 1000); run.pause(); run.currentTime = 500; return {shown}; }};
        [frames('initial'), frames('unset')].join()"#)), "7px,7px");
}

#[test]
fn an_effect_replaces_an_underlying_value_its_syntax_does_not_take() {
    let mut tab = page("<!doctype html><p id=t></p>");
    assert_eq!(eval(&mut tab, r#"
        CSS.registerProperty({ name: '--x', syntax: '<length>', inherits: false, initialValue: '5px' });
        var t = document.getElementById('t'), shown = () => getComputedStyle(t).getPropertyValue('--x');
        var under = t.animate({ '--x': ['var(--none, nothing)', 'var(--none, nothing)'] }, 1000); under.pause();
        var alone = shown(), over = t.animate({ '--x': ['10px', '30px'] }, { duration: 1000, composite: 'add' });
        over.pause(); over.currentTime = 500;
        var both = shown(); under.cancel(); [alone, both, shown()].join()"#), "5px,20px,25px");
}

#[test]
fn interpolate_size_does_not_animate() {
    let mut tab = page("<!doctype html><style>p { transition: all 1s allow-discrete } .on { interpolate-size: allow-keywords }</style><p id=t></p>");
    assert_eq!(eval(&mut tab, "var t = document.getElementById('t'); t.className = 'on'; getComputedStyle(t).interpolateSize + t.getAnimations().length"), "allow-keywords0");
}

#[test]
fn a_transition_ends_when_its_target_value_turns_attr_tainted() {
    let mut tab = page(r#"<!doctype html><style>
        #t { --u: "a"; transition: --u 100s steps(1, start) allow-discrete; background-image: image-set(var(--u)) }
        #t.on { --u: "https://x.test/b.png" } #t.same { --u: attr(data-u) }</style><p id=t data-u="https://x.test/b.png"></p>"#);
    eval(&mut tab, "var t = document.getElementById('t'), shown = () => [getComputedStyle(t).backgroundImage.includes('b.png'), t.getAnimations().length].join(); 0");
    assert_eq!(eval(&mut tab, "shown(); t.className = 'on'; shown()"), "true,1");
    assert_eq!(eval(&mut tab, "t.className = 'same'; getComputedStyle(t).backgroundImage + shown()"), "nonefalse,0");
}

#[test]
fn a_new_size_of_the_query_container_starts_animations_and_transitions() {
    let mut tab = page("<!doctype html><style>@keyframes k { from { left: 10px } to { left: 30px } }
        div { container-type: inline-size; width: 100px } p { position: relative; background: rgb(100, 100, 100) }
        @container (min-width: 200px) { p { animation: k 1s linear -0.5s paused; transition: background-color 9s steps(2, start); background: rgb(200, 200, 200) } }</style>
        <div id=c><div style='width: auto'><p id=t></p></div></div>");
    eval(&mut tab, "var [c, t] = ['c', 't'].map(id => document.getElementById(id)), shown = () => [getComputedStyle(t).left, getComputedStyle(t).backgroundColor, t.getAnimations().length].join(' '); 0");
    assert_eq!(eval(&mut tab, "shown()"), "0px rgb(100, 100, 100) 0");
    assert_eq!(eval(&mut tab, "c.style.width = '300px'; t.getAnimations().length + shown()"), "220px rgb(150, 150, 150) 2");
    assert_eq!(eval(&mut tab, "c.style.width = ''; shown()"), "0px rgb(100, 100, 100) 0");
}

#[test]
fn a_first_render_takes_its_start_from_the_settled_container_size() {
    let mut tab = page("<!doctype html><style>.c { container-type: inline-size; width: 100px } .c p { opacity: 0.5 } .c p::before { content: 'x'; opacity: 0.5 }
        @container (min-width: 60px) { .c p, .c p::before { opacity: 1; transition: opacity 9s steps(2, start) } }
        #s { display: none; transition: opacity 9s steps(2, start) }
        @container (width < 200px) { @starting-style { #s { opacity: 0.5 } } }
        @container (width > 200px) { @starting-style { #s { opacity: 0 } } }</style>
        <div id=c style='container-type: inline-size; width: 100px'><div id=s></div></div>");
    eval(&mut tab, "var c = document.getElementById('c'), s = document.getElementById('s'); 0");
    assert_eq!(eval(&mut tab, "var box = document.createElement('div'); box.className = 'c'; box.innerHTML = '<p></p>'; document.body.append(box);
        var p = box.firstChild, shown = () => [getComputedStyle(p).opacity, getComputedStyle(p, '::before').opacity, document.getAnimations().length].join(' ');
        shown()"), "1 1 0", "new boxes have no earlier style to start from");
    assert_eq!(eval(&mut tab, "p.style.opacity = 0; shown()"), "0.5 1 1", "a later change of the same boxes does");
    assert_eq!(eval(&mut tab, "c.style.width = '300px'; s.style.display = 'block'; getComputedStyle(s).opacity"), "0.5",
        "the starting style is the one of the new size");
}

#[test]
fn a_child_older_than_its_parent_inherits_the_parents_transition() {
    let mut tab = page("<!doctype html><style>div { outline: 1px solid; outline-offset: 0px } .on { outline-offset: 10px; transition: outline-offset 2s linear }
        .in { outline-offset: inherit; transition: outline-offset 2s linear }</style>");
    assert_eq!(eval(&mut tab, "var child = document.createElement('div'), parent = document.createElement('div');
        child.className = 'in'; parent.append(child); document.body.append(parent); document.body.offsetWidth;
        parent.className = 'on'; [parent, child].map(e => e.getAnimations().length).join()"), "1,0");
}
