//! `QuotaExceededError` and the `console` namespace, checked through a page.
#![forbid(unsafe_code)]

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

/// The console lines and the result of one script.
fn eval(source: &str) -> (Vec<(u8, String)>, String) {
    let mut page = PageSession::with_transport(Size::new(320., 200.), RuntimeConfig::default(), MockTransport::default());
    page.handle_command(
        PageCommand::LoadHtml { base_url: "https://example.test/".into(), html: "<!doctype html><body></body>".into() },
        &mut FixedTextMeasurer,
    );
    let mut lines = Vec::new();
    let mut result = None;
    for event in page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer) {
        match event {
            RuntimeEvent::Page(PageEvent::Console { level, message }) => lines.push((level, message)),
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                assert!(ok, "JS threw {value}");
                result = Some(value);
            }
            _ => {}
        }
    }
    (lines, result.expect("EvalResult"))
}

#[test]
fn quota_exceeded_error_is_a_dom_exception_interface() {
    let (_, failed) = eval(
        r#"
        const failed = [];
        const same = (a, b, msg) => Object.is(a, b) || failed.push(msg + ': ' + String(a) + ' != ' + String(b));
        const throws = (name, f, msg) => {
            try { f(); failed.push(msg + ': no throw'); } catch (e) { same(e.name, name, msg); }
        };
        same(Object.getPrototypeOf(QuotaExceededError), DOMException, 'interface parent');
        const e = new QuotaExceededError('full', { quota: 2, requested: 3 });
        same([e.name, e.message, e.code, e.quota, e.requested].join(), 'QuotaExceededError,full,22,2,3', 'members');
        same(e instanceof DOMException, true, 'instanceof');
        same(new QuotaExceededError().quota, null, 'default quota');
        throws('RangeError', () => new QuotaExceededError('', { quota: -1 }), 'negative');
        throws('RangeError', () => new QuotaExceededError('', { quota: 2, requested: 1 }), 'below quota');
        throws('TypeError', () => new QuotaExceededError('', { requested: NaN }), 'not finite');
        try { crypto.getRandomValues(new Uint8Array(65537)); failed.push('no quota error'); } catch (error) {
            same(error.constructor, QuotaExceededError, 'thrown by the platform');
            same(error.requested, null, 'no requested');
            same(structuredClone(error) instanceof DOMException, true, 'clone');
        }
        const named = new DOMException('m', 'QuotaExceededError');
        same(named.constructor, DOMException, 'a DOMException of that name stays one');
        same(named.code, 22, 'legacy code');
        failed.join('\n')
        "#,
    );
    assert!(failed.is_empty(), "\n{failed}");
}

#[test]
fn console_formats_counts_and_groups() {
    let (lines, shape) = eval(
        r#"
        console.log('%s has %d%%', 'disk', 42.7, 'left');
        console.count(); console.count(); console.countReset(); console.count();
        console.countReset('none');
        console.group('outer'); console.warn('inner'); console.groupEnd(); console.error('after');
        console.timeEnd('never');
        [Object.keys(globalThis).includes('console'), Object.getPrototypeOf(console) === Object.prototype,
         Object.keys(console).length].join()
        "#,
    );
    let expected = [
        (1, "disk has 42% left"),
        (1, "default: 1"),
        (1, "default: 2"),
        (1, "default: 1"),
        (2, "Count for 'none' does not exist"),
        (1, "outer"),
        (2, "  inner"),
        (3, "after"),
        (2, "Timer 'never' does not exist"),
    ];
    assert_eq!(lines.iter().map(|(level, line)| (*level, line.as_str())).collect::<Vec<_>>(), expected);
    assert_eq!(shape, "false,false,19");
}
