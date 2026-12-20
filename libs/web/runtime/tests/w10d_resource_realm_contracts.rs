#![forbid(unsafe_code)]

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::atomic::Ordering;
use std::time::Duration;

fn page() -> PageSession {
    let mut page = PageSession::with_transport(Size::new(480., 320.), RuntimeConfig::default(), MockTransport::default());
    page.handle_command(PageCommand::LoadHtml {
        base_url: "https://example.test/".into(), html: "<!doctype html><body>".into(),
    }, &mut FixedTextMeasurer);
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer)
        .into_iter().find_map(|event| match event {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                assert!(ok, "{source}: {value}");
                Some(value)
            }
            _ => None,
        }).expect("script result")
}

#[test]
fn interruption_and_retained_storage_are_independent() {
    let mut p = page();
    p.collect_garbage();
    let base = p.resource_usage().unwrap();
    assert_eq!(base.js.realm_count, 1);
    eval(&mut p, "
        var storage = new ArrayBuffer(65536), b = new Blob([storage]);
        var canvas = document.createElement('canvas');
        canvas.width = 32; canvas.height = 16; canvas.getContext('2d');
        requestAnimationFrame(() => {})");
    let held = p.resource_usage().unwrap();
    assert!(held.js.live_bytes >= base.js.live_bytes + 65536);
    assert_eq!(held.js.live_bytes, p.js_heap_stats().unwrap().allocated_bytes);
    assert!(held.js.reserved_bytes >= held.js.live_bytes);
    assert!(held.runtime.buffer_bytes >= base.runtime.buffer_bytes + 65536);
    assert_eq!(held.runtime.native_bytes - base.runtime.native_bytes, 32 * 16 * 4);
    assert!(held.runtime.queue_bytes > base.runtime.queue_bytes);
    assert_eq!(held, p.resource_usage().unwrap());

    p.abort_handle().store(true, Ordering::Release);
    let interrupted = p.resource_usage().unwrap();
    assert!(interrupted.execution.interrupt_requested);
    assert_eq!(interrupted.execution.fuel_remaining, held.execution.fuel_remaining);
    assert_eq!(interrupted.js, held.js);
    assert_eq!(interrupted.runtime, held.runtime);
    p.abort_handle().store(false, Ordering::Release);

    eval(&mut p, "var part = b.slice(1, 5), url = URL.createObjectURL(part); storage = b = null");
    p.collect_garbage();
    let shared = p.resource_usage().unwrap();
    assert_eq!(shared.runtime.buffer_bytes, held.runtime.buffer_bytes);
    assert!(shared.js.live_bytes < held.js.live_bytes);
    assert!(shared.js.peak_bytes >= held.js.live_bytes);
    eval(&mut p, "URL.revokeObjectURL(url); part = null");
    p.collect_garbage();
    assert_eq!(p.resource_usage().unwrap().runtime.buffer_bytes, base.runtime.buffer_bytes);
}

#[cfg(feature = "wasm")]
#[test]
fn wasm_charges_follow_the_buffer_and_prototypes_belong_to_the_window() {
    use makepad_web_wasm::{Val, PAGE_SIZE};
    let mut p = page();
    let initial = p.resource_usage().unwrap();
    assert_eq!(eval(&mut p, "
        var f = document.createElement('iframe'); document.body.append(f);
        var w = f.contentWindow, m = new w.WebAssembly.Memory({initial:1});
        var t = new w.WebAssembly.Table({initial:3, element:'anyfunc'});
        Object.getPrototypeOf(m) === w.WebAssembly.Memory.prototype &&
        !(m instanceof WebAssembly.Memory) && Object.getPrototypeOf(t) === w.WebAssembly.Table.prototype &&
        !(t instanceof WebAssembly.Table) && w.Document.prototype !== Document.prototype"), "true");
    let native = p.resource_usage().unwrap();
    assert_eq!(native.js.realm_count, initial.js.realm_count + 1);
    assert_eq!(native.wasm.linear_memory_bytes, PAGE_SIZE);
    assert!(native.wasm.native_reserved_bytes >= PAGE_SIZE);
    assert_eq!(native.wasm.external_memory_bytes, 0);
    assert_eq!(native.wasm.table_bytes, 3 * std::mem::size_of::<Val>());
    eval(&mut p, "var buf = m.buffer");
    let exposed = p.resource_usage().unwrap();
    assert_eq!(exposed.wasm.linear_memory_bytes, PAGE_SIZE);
    assert_eq!(exposed.wasm.external_memory_bytes, PAGE_SIZE);
    assert_eq!(exposed.wasm.native_reserved_bytes, 0);
    assert!(exposed.js.live_bytes >= native.js.live_bytes + PAGE_SIZE);
    assert_eq!(exposed.runtime.buffer_bytes, native.runtime.buffer_bytes);
    eval(&mut p, "buf = m = t = null");
    p.collect_garbage();
    assert_eq!(p.resource_usage().unwrap().wasm, initial.wasm);
}

#[test]
fn callbacks_only_run_for_the_window_and_document_that_requested_them() {
    let mut p = page();
    eval(&mut p, "
        var calls = [], f = document.createElement('iframe');
        document.body.append(f);
        f.contentWindow.requestAnimationFrame(() => calls.push('old'));
        f.contentWindow.setTimeout(() => calls.push('old timer'), 0);
        f.remove(); document.body.append(f);
        f.contentWindow.requestAnimationFrame(function() {
            calls.push(this === f.contentWindow && this.document === f.contentDocument);
        })");
    p.advance_time(Duration::from_millis(32), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "calls.join()"), "true");
}

#[test]
fn navigation_invalidates_callbacks_even_when_the_window_is_retained() {
    let mut p = page();
    eval(&mut p, "
        var calls = [], f = document.createElement('iframe');
        f.srcdoc = '<body>new'; document.body.append(f);
        var w = f.contentWindow, oldDoc = w.document, oldArray = w.Array;
        w.requestAnimationFrame(() => calls.push('old'));
        w.setTimeout(() => calls.push('old timer'), 10)");
    assert_eq!(eval(&mut p, "w.Array === oldArray && w.document !== oldDoc"), "true");
    eval(&mut p, "w.requestAnimationFrame(() => calls.push('new'))");
    p.advance_time(Duration::from_millis(32), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "calls.join()"), "new");
}
