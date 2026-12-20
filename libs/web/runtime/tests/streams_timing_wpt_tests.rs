//! High Resolution Time under a manual clock, User Timing's IDL shape, and stream objects'
//! windows and the `owning` type.

#![forbid(unsafe_code)]

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

fn page() -> PageSession {
    let mut page = PageSession::with_transport(Size::new(480., 320.), RuntimeConfig::default(), MockTransport::default());
    let load = PageCommand::LoadHtml { base_url: "https://example.com/".into(), html: "<body><iframe></iframe>".into() };
    page.handle_command(load, &mut FixedTextMeasurer);
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { value, .. }) => Some(value),
        _ => None,
    }).unwrap_or_default()
}

fn all_true(page: &mut PageSession, checks: &[&str]) {
    let source = format!("var w = document.querySelector('iframe').contentWindow; \
        var thrown = fn => {{ try {{ fn(); return 'nothing' }} catch (e) {{ return e.name }} }}; \
        [{}].map((ok, i) => ok === true ? '' : i + ':' + ok).filter(String).join()", checks.join(","));
    assert_eq!(eval(page, &source), "", "{checks:?}");
}

#[test]
fn a_spin_on_a_manual_clock_finishes() {
    let mut page = page();
    page.advance_time(Duration::from_millis(20), false, &mut FixedTextMeasurer);
    all_true(&mut page, &[
        // A spin on the clock finishes, at the coarsened resolution.
        "performance.now() === performance.now()",
        "(() => { const a = performance.now(); let b = a; while (b - a < 3) b = performance.now(); return b % 0.125 === 0 })()",
    ]);
    // A timeout set after such a spin waits its whole delay from the last reading.
    eval(&mut page, "var read = performance.now(), fired; setTimeout(() => fired = performance.now() - read, 10)");
    page.advance_time(Duration::from_millis(10), false, &mut FixedTextMeasurer);
    all_true(&mut page, &["fired >= 10"]);
}

#[test]
fn user_timing_follows_its_idl() {
    all_true(&mut page(), &[
        "PerformanceMark.prototype.hasOwnProperty('detail') && PerformanceMeasure.prototype.hasOwnProperty('detail')",
        "performance.mark('a', { detail: { n: 1 } }).detail.n === 1 && performance.getEntriesByName('a')[0].detail.n === 1",
        "thrown(() => Object.getOwnPropertyDescriptor(PerformanceMeasure.prototype, 'detail').get.call(performance.mark('b'))) === 'TypeError'",
        "thrown(() => performance.clearMarks.call(null)) === 'TypeError'",
        // A number as the start of `measure` names a mark.
        "thrown(() => performance.measure('m', 51.15)) === 'SyntaxError'",
    ]);
}

#[test]
fn stream_objects_belong_to_the_streams_window() {
    all_true(&mut page(), &[
        "w.ReadableStream.prototype.getReader.call(new ReadableStream()) instanceof ReadableStreamDefaultReader",
        "w.ReadableStream.prototype.tee.call(new ReadableStream())[1] instanceof ReadableStream",
        "new w.ReadableStreamDefaultReader(new ReadableStream()) instanceof w.ReadableStreamDefaultReader",
    ]);
}

#[test]
fn an_owning_stream_takes_its_chunks() {
    let mut page = page();
    eval(&mut page, "var buffer = new ArrayBuffer(8), got, second; \
        const [a, b] = new ReadableStream({ type: 'owning', start(c) { c.enqueue(buffer, { transfer: [buffer] }) } }).tee(); \
        a.getReader().read().then(r => got = r.value); b.getReader().read().then(r => second = r.value)");
    all_true(&mut page, &[
        "buffer.byteLength === 0 && got.byteLength === 8 && second.byteLength === 8 && got !== second",
        "thrown(() => new ReadableStream({ start(c) { c.enqueue(1, { transfer: [new ArrayBuffer(1)] }) } })) === 'TypeError'",
    ]);
}

#[test]
fn media_values_exist_without_a_secure_context() {
    let mut page = PageSession::with_transport(Size::new(480., 320.), RuntimeConfig::default(), MockTransport::default());
    let load = PageCommand::LoadHtml { base_url: "http://example.com/".into(), html: "<body><iframe></iframe>".into() };
    page.handle_command(load, &mut FixedTextMeasurer);
    all_true(&mut page, &["!isSecureContext && typeof VideoDecoder === 'undefined'",
        "structuredClone(new VideoFrame(new Uint8Array(4), { format: 'RGBA', codedWidth: 1, codedHeight: 1, timestamp: 7 }), { transfer: [] }).timestamp === 7"]);
}

#[test]
fn a_transferred_stream_pipes_through_a_hidden_port() {
    let mut page = page();
    eval(&mut page, "var out = [], ports, source = new ReadableStream({ start(c) { c.enqueue('a'); c.close() } }); \
        onmessage = async e => { ports = e.ports.length; const reader = e.data.getReader(); \
            for (;;) { const r = await reader.read(); if (r.done) break; out.push(r.value) } out.push('done') }; \
        postMessage(source, '*', [source])");
    assert_eq!(eval(&mut page, "source.locked"), "true");
    for _ in 0..64 { page.advance_time(Duration::from_millis(5), false, &mut FixedTextMeasurer); }
    assert_eq!(eval(&mut page, "[ports, out.join()].join('|')"), "0|a,done");
}
