#![forbid(unsafe_code)]
//! Shadow-tree scoping (font families, parts, nested slots, namespaces) and the container
//! queries of pseudo-elements and named style containers.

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
fn a_shadow_tree_font_family_keeps_its_authored_name() {
    let mut tab = Tab::new("<div id=h><template shadowrootmode=open><style>\
        @font-face { font-family: Own; src: url(own.woff) } p { font-family: Own, serif }\
        </style><p>x</p></template></div>");
    assert_eq!(tab.eval("getComputedStyle(h.shadowRoot.querySelector('p')).fontFamily"), "Own, serif");
}

#[test]
fn parts_and_nested_slots_reach_computed_pseudo_styles() {
    let mut tab = Tab::new("<style>#h::part(p)::before { content: 'x'; color: rgb(0, 128, 0) }</style>\
        <div id=h><template shadowrootmode=open><style>i::before { content: 'x'; color: red }</style>\
        <i part=p></i></template></div>\
        <div id=o><template shadowrootmode=open><div><template shadowrootmode=open>\
        <style>::slotted(b) { color: rgb(0, 0, 255) !important }</style><slot></slot></template>\
        <style>::slotted(b) { color: red !important }</style><slot></slot></div></template><b id=b>t</b></div>");
    assert_eq!(tab.eval("getComputedStyle(h.shadowRoot.querySelector('i'), '::before').color"), "rgb(0, 128, 0)");
    assert_eq!(tab.eval("getComputedStyle(b).color"), "rgb(0, 0, 255)");
}

#[test]
fn pseudo_elements_and_named_style_queries_find_their_containers() {
    let mut tab = Tab::new("<style>#c { container-type: inline-size; width: 100px }\
        #c::after { content: 'x'; color: red } #n { container-name: n; --on: yes }\
        @container (max-width: 200px) { #c::after { color: rgb(0, 128, 0) } }\
        @container n style(--on: yes) { #t { color: rgb(0, 128, 0) } }</style>\
        <div id=c></div><div id=n><div style='--on: no'><p id=t>t</p></div></div>");
    assert_eq!(tab.eval("getComputedStyle(c, '::after').color"), "rgb(0, 128, 0)");
    assert_eq!(tab.eval("getComputedStyle(t).color"), "rgb(0, 128, 0)");
}

#[test]
fn declared_namespaces_limit_type_selectors() {
    let mut tab = Tab::new("<style>@namespace x 'http://www.w3.org/1999/xhtml'; @namespace f 'urn:other';\
        x|p { color: rgb(0, 128, 0) } f|p { color: red }</style><p id=t>t</p>");
    assert_eq!(tab.eval("getComputedStyle(t).color"), "rgb(0, 128, 0)");
    assert_eq!(tab.eval("try { document.querySelector('x|p'); 'ran' } catch (e) { e.name }"), "SyntaxError");
}

#[test]
fn a_declarative_manual_root_takes_script_assignment() {
    let mut tab = Tab::new("<div id=h><template shadowrootmode=open shadowrootslotassignment=manual>\
        <slot><i>fallback</i></slot></template><b id=b>t</b></div>");
    assert_eq!(tab.eval("const s = h.shadowRoot.querySelector('slot'); h.shadowRoot.slotAssignment + ' ' + s.assignedNodes().length"), "manual 0");
    assert_eq!(tab.eval("s.assign(b); (b.assignedSlot === s) + ' ' + s.assignedNodes().length + ' ' + (b.getBoundingClientRect().width > 0)"), "true 1 true");
}
