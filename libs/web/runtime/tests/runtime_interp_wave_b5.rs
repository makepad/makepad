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
        function sample(property, values, time) {
            const frames = values.map(value => ({ [property]: value }));
            const effect = target.animate(frames, { duration: 100, fill: 'both' });
            effect.pause();
            effect.currentTime = time;
            const value = getComputedStyle(target)[property];
            effect.cancel();
            return value;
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
fn mixed_shape_commands_keep_percentages_relative_to_the_reference_box() {
    let mut page = page();
    assert_eq!(js(&mut page, r#"sample('clipPath', [
        'path("M 0 0 L 10 20 Z")',
        'shape(from 0px 0px, line to 50% 40px, close)'
    ], 50)"#), "shape(from 0px 0px, line to calc(25% + 5px) 30px, close)");
    assert_eq!(js(&mut page, r#"sample('clipPath', [
        'shape(from 0px 0px, arc to 20px 10px of 10% 10%)',
        'shape(from 0px 0px, arc to 30px 20px of 20% 20% cw)'
    ], 50)"#), "shape(from 0px 0px, arc to 25px 15px of 15% 15% cw)");
}

#[test]
fn three_keyframes_choose_compatibility_and_discrete_midpoint_per_interval() {
    let mut page = page();
    let result = js(&mut page, r#"
        const frames = ['path("M 0 0 H 10")', 'path("M 0 0 H 30")', 'path("M 0 0 L 2 4")'];
        [25, 74, 75].map(t => sample('clipPath', frames, t)).join('|')
    "#);
    assert_eq!(result, r#"path("M 0 0 H 20")|path("M 0 0 H 30")|path("M 0 0 L 2 4")"#);
}

#[test]
fn intrinsic_dimensions_and_object_view_box_sample_through_computed_style() {
    let mut page = page();
    let result = js(&mut page, r#"[
        sample('containIntrinsicSize', ['auto 10px 20px', 'auto 30px 60px'], 25),
        sample('objectViewBox', ['inset(5% 10px)', 'inset(25% 30px)'], 25)
    ].join('|')"#);
    assert_eq!(result, "auto 15px 30px|inset(10% 15px)");
}

#[test]
fn basic_shapes_mix_radii_vertices_and_offsets_on_their_reference_box() {
    let mut page = page();
    let result = js(&mut page, r#"[
      sample('clipPath', ['inset(0px round 2px / 4px)', 'inset(10px round 6px / 12px)'], 50),
      sample('clipPath', ['polygon(round 2px, 0px 0px, 20px 10px, 10px 20px)',
                          'polygon(0px 0px, 40px 30px, 30px 40px)'], 50),
      sample('clipPath', ['circle(10px at 10% 30%)', 'circle(20px at 50% 70%)'], 50),
      sample('clipPath', ['ellipse(10px 20px at 10% 20%)', 'ellipse(30px 40px at 30% 60%)'], 50),
      sample('clipPath', ['xywh(10% 20% 60% 40%)', 'rect(30% 80% 70% 20%)'], 50)
    ].join('|')"#);
    assert_eq!(result, concat!("inset(5px round 4px / 8px)|polygon(round 1px, 0px 0px, 30px 20px, 20px 30px)|",
        "circle(15px at 30% 50%)|ellipse(20px 30px at 20% 40%)|inset(25% 25% 35% 15%)"));
}

#[test]
fn fill_rules_and_command_count_mismatches_switch_at_half_progress() {
    let mut page = page();
    let result = js(&mut page, r#"
        const path = 'path("M 0 0 L 10 10 Z")';
        const changes = ['path(evenodd, "M 0 0 L 10 10 Z")', 'path("M 0 0 L 10 10")'];
        changes.every(to => sample('clipPath', [path, to], 49) === path &&
                            sample('clipPath', [path, to], 50) === to)
    "#);
    assert_eq!(result, "true");
}
