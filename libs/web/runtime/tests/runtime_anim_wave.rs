#![forbid(unsafe_code)]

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
fn registered_tracks_and_dependent_styles_sample_at_fractional_progress() {
    let mut tab = page(r#"<!doctype html><style>
        @property --x { syntax: '<length>'; inherits: true; initial-value: 0px }
        @property --n { syntax: '<number>'; inherits: false; initial-value: 1 }
        @property --p { syntax: '<percentage>'; inherits: false; initial-value: 0% }
        @property --angle { syntax: '<angle>'; inherits: false; initial-value: 0deg }
        @property --paint { syntax: '<color>'; inherits: true; initial-value: black }
        @property --offset { syntax: '<length-percentage>'; inherits: false; initial-value: 0px }
        #a { font-size: 20px; margin-left: var(--offset); }
        #child { width: var(--x); background-color: var(--paint); }
        </style><div id="a"><div id="child"></div></div>"#);
    let sampled = eval(&mut tab, r#"
        const a = document.getElementById('a'), child = document.getElementById('child');
        const anim = a.animate([
          {'--x':'1em', '--n':'1', '--p':'20%', '--angle':'0.5turn', '--paint':'black', '--offset':'0px', '--tag':'start'},
          {'--x':'3em', '--n':'5', '--p':'60%', '--angle':'360deg', '--paint':'white', '--offset':'40%', '--tag':'end'}
        ], {duration:100, fill:'both'});
        anim.pause(); anim.currentTime = 25;
        const s = getComputedStyle(a);
        [getComputedStyle(child).width, s.getPropertyValue('--n'), s.getPropertyValue('--p'),
         s.getPropertyValue('--angle'), getComputedStyle(child).backgroundColor, s.getPropertyValue('--tag'),
         s.getPropertyValue('--offset')].join('|')"#);
    assert_eq!(sampled, "30px|2|30%|225deg|rgb(64, 64, 64)|start|10%");
    assert_eq!(eval(&mut tab, "anim.currentTime = 50; getComputedStyle(a).getPropertyValue('--tag')"), "end");
    assert_eq!(eval(&mut tab, r#"
        const inner = child.animate([{'--x':'5px', opacity:0}, {'--x':'25px', opacity:1}], 100);
        inner.pause(); inner.currentTime = 25; anim.currentTime = 75;
        [getComputedStyle(child).width, getComputedStyle(child).opacity, getComputedStyle(child).backgroundColor].join('|')
    "#), "10px|0.25|rgb(191, 191, 191)");
}

#[test]
fn negative_delay_and_ready_on_the_virtual_timeline() {
    let mut tab = page("<!doctype html><style>@keyframes fade { from {opacity:0} to {opacity:1} } </style><div id='a'></div>");
    assert_eq!(eval(&mut tab, r#"
        const a = document.getElementById('a');
        a.style.animation = 'fade 20s steps(2, jump-end) -9.95s';
        const anim = a.getAnimations()[0];
        let order = [];
        anim.ready.then(v => order.push(v === anim ? 'ready' : 'wrong'));
        Promise.resolve().then(() => order.push('microtask'));
        [anim.currentTime, getComputedStyle(a).opacity, anim.ready === anim.ready].join('|')
    "#), "0|0|true");
    tab.advance_time(Duration::from_millis(50), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut tab, "[order.join(','), getComputedStyle(a).opacity].join('|')"), "microtask,ready|0.5");
    assert_eq!(eval(&mut tab, r#"
        const played = anim.ready;
        anim.pause();
        const pausing = anim.ready;
        let reason;
        pausing.catch(e => reason = e.name);
        anim.cancel();
        played !== pausing && pausing !== anim.ready
    "#), "true");
    assert_eq!(eval(&mut tab, "reason"), "AbortError");
}

#[test]
fn pseudo_effects_have_independent_targets_and_clocks() {
    let mut tab = page(r#"<!doctype html><style>
        @keyframes fade { from { opacity:0 } to { opacity:1 } }
        #host::before, #host::after { content:'x'; animation:fade 1s linear both paused; }
        </style><div id="host"></div>"#);
    assert_eq!(eval(&mut tab, r#"
        const host = document.getElementById('host');
        const list = document.getAnimations();
        for (const a of list) {
          a.currentTime = a.effect.pseudoElement === '::before' ? 250 : 750;
        }
        [list.length, host.getAnimations().length, host.getAnimations({subtree:true}).length,
         list.every(a => a.effect.target === host), getComputedStyle(host,'::before').opacity,
         getComputedStyle(host,'::after').opacity].join('|')
    "#), "2|0|2|true|0.25|0.75");
}

#[test]
fn filter_transform_composition_and_inherited_currentcolor() {
    let mut tab = page(r#"<!doctype html><style>
        #a { backdrop-filter: brightness(0.25); filter: blur(2px); transform: scale(2); }
        #c { background-color: color-mix(in srgb, currentcolor 50%, white); }
        </style><div id='a'><div id='c'></div></div>"#);
    assert_eq!(eval(&mut tab, r#"
        const a = document.getElementById('a'), c = document.getElementById('c');
        const x = a.animate([{backdropFilter:'brightness(0.5)', transform:'scale(2)'}, {backdropFilter:'brightness(1.5)', transform:'scale(4)'}],
                            {duration:100, composite:'accumulate'});
        const y = a.animate([{filter:'blur(8px)'}, {filter:'blur(12px)'}], {duration:100, composite:'add'});
        const z = a.animate([{color:'black'}, {color:'red'}], 100);
        for (const anim of [x,y,z]) { anim.pause(); anim.currentTime = 50; }
        const s = getComputedStyle(a);
        [s.backdropFilter, s.filter, s.transform, getComputedStyle(c).backgroundColor].join('|')
    "#), "brightness(0.25)|blur(2px) blur(10px)|matrix(4, 0, 0, 4, 0, 0)|color(srgb 0.75098 0.5 0.5)");
}

#[test]
fn discrete_transition_boundaries_and_infinite_keyframe_lengths() {
    let mut tab = page(r#"<!doctype html><div id="a" style="border-top-style:solid;visibility:visible;display:block;
        transition: all 1s linear; transition-behavior: allow-discrete"></div>
        <div id="b" style="position:relative"></div>"#);
    assert_eq!(eval(&mut tab, r#"
        const a = document.getElementById('a');
        a.style.borderTopStyle = 'dashed'; a.style.visibility = 'hidden'; a.style.display = 'none';
        const ts = a.getAnimations();
        function at(t) { for (const anim of ts) { anim.pause(); anim.currentTime=t; }
                         const s = getComputedStyle(a);
                         return [s.borderTopStyle, s.visibility, s.display].join('/'); }
        [at(0), at(499), at(500), at(999), at(1000)].join('|')
    "#), "solid/visible/block|solid/visible/block|dashed/visible/block|dashed/visible/block|dashed/hidden/none");
    assert_eq!(eval(&mut tab, r#"
        const b = document.getElementById('b');
        const anim = b.animate([{left:'calc(infinity * 1px)'}, {left:'10px'}], {duration:100, fill:'both'});
        anim.pause();
        function leftAt(t) { anim.currentTime=t; return parseFloat(getComputedStyle(b).left); }
        const start = leftAt(0), mid = leftAt(50);
        Number.isFinite(start) && start > 100 && mid === start && leftAt(100) === 10
    "#), "true");
}

#[test]
fn inheriting_child_follows_its_transitioning_parent_without_its_own_transition() {
    let mut tab = page(r#"<!doctype html><style>
        #p { letter-spacing: 0px; left: 0px; transition: all 100s linear; }
        #p.to { letter-spacing: 100px; left: 100px; }
        #c { letter-spacing: inherit; left: 0px; transition: all 100s linear; }
        #c.to { left: 100px; }
        </style><div id="p"><div id="c"></div></div>"#);
    // The child inherits letter-spacing but sets `left` itself, to the same values.
    assert_eq!(eval(&mut tab, r#"
        const p = document.getElementById('p'), c = document.getElementById('c');
        getComputedStyle(c).left; p.className = c.className = 'to';
        for (const t of p.getAnimations()) { t.pause(); t.currentTime = 25000; }
        [c.getAnimations().map(t => t.transitionProperty).join(), getComputedStyle(p).letterSpacing,
         getComputedStyle(c).letterSpacing].join('|')
    "#), "left|25px|25px");
    assert_eq!(eval(&mut tab, "for (const t of p.getAnimations()) t.finish(); getComputedStyle(c).letterSpacing"), "100px");
}

#[test]
fn computed_timing_follows_phases_iterations_and_direction() {
    let mut tab = page(r#"<!doctype html><style>
        @keyframes k { to { opacity: 0 } }
        #a { animation: k 0s 100s infinite; } #b { animation: k 0s 10.5 both; }
        #c { animation: k 100s 3.5 alternate; }
        </style><div id="a"></div><div id="b"></div><div id="c"></div>"#);
    assert_eq!(eval(&mut tab, r#"
        const t = id => document.getElementById(id).getAnimations()[0];
        const a = t('a').effect.getComputedTiming(), b = t('b');
        const first = b.effect.getComputedTiming().currentIteration;
        b.currentTime = -2000;
        const c = t('c'); c.currentTime = 150000;
        const ct = c.effect.getComputedTiming();
        [a.endTime, a.activeDuration, a.progress, a.currentIteration, first,
         b.effect.getComputedTiming().currentIteration, ct.currentIteration, ct.progress].join()
    "#), "100000,0,,,10,0,1,0.5");
}
