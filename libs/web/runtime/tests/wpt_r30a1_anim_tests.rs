#![forbid(unsafe_code)]

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

fn page() -> PageSession {
    let mut tab = PageSession::with_transport(
        Size::new(200., 100.), RuntimeConfig::default(), MockTransport::default(),
    );
    tab.handle_command(
        PageCommand::LoadHtml { base_url: "https://example.test/".into(),
            html: "<!doctype html><div id='target'></div>".into() }, &mut FixedTextMeasurer,
    );
    js(&mut tab, r#"
        const target = document.getElementById('target');
        // Samples `property` of a paused 100 ms animation at `time` over `underlying`.
        function sample(property, underlying, frames, time, options) {
            target.style.setProperty(property, underlying);
            const keyframes = frames.map(([value, composite]) => ({ [property]: value, composite }));
            const effect = target.animate(keyframes, Object.assign({ duration: 100, fill: 'both' }, options));
            effect.pause();
            effect.currentTime = time;
            const value = getComputedStyle(target).getPropertyValue(property);
            effect.cancel();
            target.style.removeProperty(property);
            return value;
        }
        let registered = 0;
        function register(syntax, initialValue) {
            const name = '--p' + registered++;
            CSS.registerProperty({ name, syntax, inherits: false, initialValue });
            return name;
        }
    "#);
    tab
}

fn js(page: &mut PageSession, script: &str) -> String {
    page.handle_command(
        PageCommand::EvalJs { id: 1, source: script.into() }, &mut FixedTextMeasurer,
    ).into_iter().find_map(|event| match event {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "script threw {value}: {script}");
            Some(value)
        }
        _ => None,
    }).expect("script result")
}

#[test]
fn corner_radii_interpolate_and_add_both_axes() {
    let mut page = page();
    let result = js(&mut page, r#"[
        sample('border-top-left-radius', '0px', [['100px 120px'], ['200px 60px']], 50),
        sample('border-bottom-right-radius', '40px 140px', [['100px 120px', 'replace'], ['160px 60px', 'add']], 50),
        sample('border-top-right-radius', '40px 60px', [['60px 140px', 'add'], ['200px 120px', 'replace']], 100),
    ].join('|')"#);
    assert_eq!(result, "150px 90px|150px 160px|200px 120px");
}

#[test]
fn font_size_and_baseline_shift_add_onto_the_underlying_value_once() {
    let mut page = page();
    let result = js(&mut page, r#"[
        sample('font-size', '50px', [['100px', 'add'], ['200px', 'add']], 50),
        sample('baseline-shift', '50px', [['100px', 'add'], ['200px', 'add']], 50),
        sample('baseline-shift', '50px', [['100px', 'add'], ['200px', 'replace']], 50),
    ].join('|')"#);
    assert_eq!(result, "200px|200px|175px");
}

#[test]
fn registered_custom_properties_interpolate_lists_integers_and_transforms() {
    let mut page = page();
    let result = js(&mut page, r#"[
        sample(register('<integer>', '0'), '0', [['0'], ['10']], 24),
        sample(register('<length>+', '0px'), '0px', [['10px 20px'], ['20px 40px']], 50),
        sample(register('<time>#', '0s'), '0s', [['1s, 2s'], ['2s, 4s']], 50),
        sample(register('<transform-list>', 'translateX(0px)'), 'translateX(0px)', [['translateX(100px) scale(2)'], ['translateX(200px) scale(4)']], 50),
        sample(register('<length>+', '0px'), '0px', [['10px'], ['20px 30px']], 25),
        sample(register('<length>+', '0px'), '0px', [['10px'], ['20px 30px']], 75),
    ].join('|')"#);
    assert_eq!(result, "2|15px 30px|1.5s, 3s|translateX(150px) scale(3)|10px|20px 30px");
}

#[test]
fn registered_custom_properties_add_and_accumulate_iterations() {
    let mut page = page();
    let result = js(&mut page, r#"
        const n = register('<integer>', '0');
        const t = register('<transform-list>', 'translateX(0px)');
        const accumulate = { duration: 100, iterations: 3, iterationComposite: 'accumulate' };
        [
            sample(n, '5', [['1', 'add'], ['3', 'add']], 50),
            sample(t, 'translateX(100px) scale(2)', [['translateX(200px) scale(3)', 'add'], ['translateX(300px) scale(4)', 'add']], 50),
            sample(n, '0', [['0'], ['10']], 250, accumulate),
            sample(t, 'translateX(0px)', [['translateX(0px) scale(3)'], ['translateX(100px) scale(4)']], 250, accumulate),
        ].join('|')
    "#);
    assert_eq!(result, "7|translateX(100px) scale(2) translateX(250px) scale(3.5)|25|translateX(250px) scale(9.5)");
}

#[test]
fn registered_custom_properties_transition_under_all_and_from_the_previous_value() {
    let mut page = page();
    let result = js(&mut page, r#"
        const n = register('<integer>', '0');
        target.style.transition = 'all 100s -50s linear';
        getComputedStyle(target).getPropertyValue(n);
        target.style.setProperty(n, '10');
        const first = getComputedStyle(target).getPropertyValue(n);
        const count = target.getAnimations().length;
        target.style.setProperty(n, '20');
        const second = getComputedStyle(target).getPropertyValue(n);
        [first, count, second].join('|')
    "#);
    assert_eq!(result, "5|1|13");
}

#[test]
fn marker_animations_and_transitions_run_on_the_marker_box() {
    let mut page = page();
    let result = js(&mut page, r#"
        const style = document.createElement('style');
        style.textContent = `
            .a::marker { animation: grow 2s -1s paused linear; }
            @keyframes grow { from { font-size: 10px; } to { font-size: 30px; } }
            .t::marker { transition: color 2s -1s linear; }
            .t.to::marker { color: rgb(0, 0, 200); }`;
        document.head.append(style);
        const list = document.createElement('ul');
        const item = document.createElement('li');
        item.textContent = 'x';
        list.append(item);
        document.body.append(list);
        const marker = getComputedStyle(item, '::marker');
        item.className = 'a';
        const animated = [marker.fontSize, document.getAnimations().map(a => a.effect.pseudoElement).join()];
        item.className = 't';
        marker.color;
        item.className = 't to';
        animated.concat([marker.color]).join('|')
    "#);
    assert_eq!(result, "20px|::marker|rgb(0, 0, 100)");
}

#[test]
fn custom_transitions_start_one_after_another_on_one_element() {
    let mut page = page();
    let run = r#"
        (function run(syntax, from, to) {
            const name = register(syntax, from);
            const before = getComputedStyle(target).getPropertyValue(name);
            target.style.transition = `${name} 1s -500ms linear allow-discrete`;
            target.style.setProperty(name, to);
            const animations = target.getAnimations();
            animations.forEach(a => a.pause());
            return [before, animations.length, getComputedStyle(target).getPropertyValue(name)].join(' ');
        })"#;
    let first = js(&mut page, &format!("{run}('<angle>#', '100deg, 200deg', '300deg')"));
    page.advance_time(std::time::Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let second = js(&mut page, &format!("{run}('<integer>', '100', '200')"));
    page.advance_time(std::time::Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let third = js(&mut page, &format!("{run}('<length>+', '1px 2px', '3px')"));
    assert_eq!([first, second, third].join("|"), "100deg, 200deg 1 300deg|100 1 150|1px 2px 1 3px");
}
