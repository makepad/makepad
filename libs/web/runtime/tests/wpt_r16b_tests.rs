#![forbid(unsafe_code)]
//! `scroll-state()` container queries and the scroll snapping they report.
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(3);

struct Tab(PageSession);

impl Tab {
    fn new(body: &str) -> Self {
        let mut page = PageSession::new(Size::new(400., 300.), RuntimeConfig::default());
        page.handle_command(
            PageCommand::LoadHtml { base_url: "https://page.test/".into(), html: format!("<!doctype html><body>{body}") },
            &mut FixedTextMeasurer,
        );
        page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
        Self(page)
    }

    fn eval(&mut self, source: &str) -> String {
        let command = PageCommand::EvalJs { id: 1, source: source.into() };
        let value = self.0.handle_command(command, &mut FixedTextMeasurer).into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                assert!(ok, "{value} while evaluating {source}");
                Some(value)
            }
            _ => None,
        });
        value.expect("eval result")
    }
}

#[test]
fn scroll_state_queries_follow_scrolling() {
    let mut tab = Tab::new("<style>#s { container-type: scroll-state; overflow-y: scroll; height: 100px }\
        #f { height: 400px } #t { --top: no; --bottom: no }\
        @container scroll-state(scrollable: top) { #t { --top: yes } }\
        @container scroll-state(scrollable: block-end) { #t { --bottom: yes } }</style>\
        <div id=s><div id=f><i id=t></i></div></div>");
    let read = "getComputedStyle(t).getPropertyValue('--top') + getComputedStyle(t).getPropertyValue('--bottom')";
    assert_eq!(tab.eval(read), "noyes");
    tab.eval("s.scrollTop = 100");
    assert_eq!(tab.eval(read), "yesyes");
    tab.eval("s.scrollTop = 1000");
    assert_eq!(tab.eval(read), "yesno");
    assert_eq!(tab.eval("getComputedStyle(s).containerType"), "scroll-state");
}

#[test]
fn a_sticky_box_is_stuck_and_a_snap_target_is_snapped() {
    let mut tab = Tab::new("<style>body { margin: 0 } #s { overflow-y: scroll; height: 100px }\
        #k { container-type: scroll-state; position: sticky; top: 0; height: 20px }\
        @container scroll-state(stuck: top) { #t { --stuck: yes } }\
        #p { overflow-y: scroll; height: 100px; scroll-snap-type: y mandatory }\
        .a { container-type: scroll-state; scroll-snap-align: start; height: 100px }\
        @container scroll-state(snapped: block) { b { --snapped: yes } }</style>\
        <div id=s><div style='height:50px'></div><div id=k><i id=t></i></div><div style='height:400px'></div></div>\
        <div id=p><div class=a><b id=one></b></div><div class=a><b id=two></b></div></div>");
    let stuck = "getComputedStyle(t).getPropertyValue('--stuck')";
    let snapped = "getComputedStyle(one).getPropertyValue('--snapped') + '|' + getComputedStyle(two).getPropertyValue('--snapped')";
    assert_eq!(tab.eval(stuck), "");
    assert_eq!(tab.eval(snapped), "yes|");
    tab.eval("s.scrollTop = 80; p.scrollTop = 90");
    assert_eq!(tab.eval(stuck), "yes");
    assert_eq!(tab.eval(snapped), "|yes");
    assert_eq!(tab.eval("p.scrollTop"), "100");
}
