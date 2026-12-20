#![forbid(unsafe_code)]
//! Script-implemented interfaces print as native code, and `chrome.loadTimes()` reports the first paint.

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

fn page() -> PageSession {
    let mut page = PageSession::with_transport(Size::new(240., 120.), RuntimeConfig::default(), MockTransport::default());
    page.handle_command(
        PageCommand::LoadHtml { base_url: "https://native.test/".into(), html: "<body><p>painted</p></body>".into() },
        &mut FixedTextMeasurer,
    );
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(3));
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let command = PageCommand::EvalJs { id: 1, source: source.into() };
    page.handle_command(command, &mut FixedTextMeasurer).into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "{value} while evaluating {source}");
            Some(value)
        }
        _ => None,
    }).expect("eval result")
}

#[test]
fn script_implemented_interfaces_print_as_native_code() {
    let mut page = page();
    assert_eq!(eval(&mut page, "String(XPathResult)"), "function XPathResult() { [native code] }");
    assert_eq!(eval(&mut page, "Function.prototype.toString.call(XPathExpression.prototype.evaluate)"),
        "function evaluate() { [native code] }");
}

#[test]
fn load_times_reports_the_first_paint() {
    let mut page = page();
    assert_eq!(eval(&mut page, "const t = chrome.loadTimes(); String(t.firstPaintTime >= t.startLoadTime && t.firstPaintTime > 0)"), "true");
}
