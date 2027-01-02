//! Heap allocations of an accessibility snapshot's nodes.
#[path = "../../../../platform/src/test_alloc.rs"]
mod test_alloc;

use makepad_web_types::*;
use std::hint::black_box;
use test_alloc::measured;

const LONG: &str = "A description too long to be stored inside of the node itself";

fn node(stable_key: u64, description: &str, options: Vec<WebA11yOptionSummary>) -> WebA11yNode {
    WebA11yNode {
        stable_key, ref_id: None, parent_key: None, depth: 1, role: WebA11yRole::ComboBox,
        tag: "select".into(), input_type: "".into(), name: "Accept".into(),
        description: description.into(), value: "Everything".into(), placeholder: "Choose one".into(), href: "/terms".into(),
        states: WebA11yStates::empty(), toggle: WebA11yToggle::None, live: WebA11yLive::Off, level: 0,
        range: None, options, bounds: Rect::default(), clipped_bounds: Rect::default(),
        hit_point: None, is_captcha: false,
    }
}

#[test]
fn short_texts_take_no_allocation() {
    let options = || (0..10).map(|_| WebA11yOptionSummary {
        value: "nl".into(), label: "Netherlands".into(), selected: false, disabled: false,
    }).collect::<Vec<_>>();
    let nodes = |description, with_options: bool| (0..100)
        .map(|i| node(i, description, if with_options { options() } else { Vec::new() })).collect::<Vec<_>>();
    let (short, long, select) = (nodes("", false), nodes(LONG, false), nodes("", true));
    assert!(short[0].name == "Accept" && long[0].description == LONG && select[0].options[0].label == "Netherlands");
    let counts = [
        // the list
        ("build", measured(|| drop(black_box(nodes("", false)))), 1),
        ("clone", measured(|| drop(black_box(short.clone()))), 1),
        ("clone with long descriptions", measured(|| drop(black_box(long.clone()))), 1),
        // the list, and the option list of each node
        ("clone with ten options", measured(|| drop(black_box(select.clone()))), 101),
    ];
    assert!(counts.iter().all(|(_, n, most)| n <= most), "{counts:?}");
}
