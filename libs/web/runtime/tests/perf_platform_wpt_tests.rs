//! Each window has its own performance timeline (High Resolution Time, User Timing L3),
//! `Screen` attributes are read-only, `NetworkInformation` is an `EventTarget`, and a frame's
//! window reaches its parent as its `WindowProxy`.

#![forbid(unsafe_code)]

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent, WireProfile};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

/// Each check runs in a page with one `about:blank` frame, `f`, whose window is `w`;
/// `thrown(fn)` is the name of what `fn` throws.
fn all_true_with(config: RuntimeConfig, checks: &[&str]) {
    let mut page = PageSession::with_transport(Size::new(480., 320.), config, MockTransport::default());
    let load = PageCommand::LoadHtml { base_url: "https://example.com/".into(), html: "<body><iframe></iframe>".into() };
    page.handle_command(load, &mut FixedTextMeasurer);
    let source = format!("var f = document.querySelector('iframe'), w = f.contentWindow; \
        var thrown = fn => {{ try {{ fn(); return 'nothing' }} catch (e) {{ return e.name }} }}; \
        [{}].map((ok, i) => ok === true ? '' : i + ':' + ok).filter(String).join()", checks.join(","));
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source }, &mut FixedTextMeasurer);
    let result = events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { value, .. }) => Some(value),
        _ => None,
    });
    assert_eq!(result.as_deref(), Some(""), "{checks:?}");
}

fn all_true(checks: &[&str]) {
    all_true_with(RuntimeConfig::default(), checks);
}

#[test]
fn each_window_has_its_own_timeline() {
    all_true(&[
        "(() => { const m = w.performance.mark('x'); return m instanceof w.PerformanceMark && m instanceof w.PerformanceEntry && !(m instanceof PerformanceMark) })()",
        "performance.getEntriesByName('x').length === 0 && w.performance.getEntriesByName('x').length === 1",
        "(() => { performance.mark('y'); return w.performance.getEntriesByName('y').length === 0 })()",
        "(() => { w.performance.clearMarks(); return performance.getEntriesByName('y').length === 1 && w.performance.getEntries().length === 0 })()",
        "thrown(() => w.performance.measure('m', 'y')) === 'SyntaxError'",
        "w.eval(`performance.mark('z') instanceof PerformanceMark && performance.measure('zz', 'z') instanceof PerformanceMeasure`)",
        "performance.mark.call(w.performance, 'called') && w.performance.getEntriesByName('called').length === 1",
        "w.performance.timeOrigin >= performance.timeOrigin",
        "w.performance.timing === w.performance.timing && w.performance.timing !== performance.timing",
        "w.performance.timing instanceof w.PerformanceTiming && !(w.performance.timing instanceof PerformanceTiming)",
        "Object.getOwnPropertyDescriptor(Performance.prototype, 'timing').get.call(w.performance) === w.performance.timing",
        "Object.getOwnPropertyDescriptor(PerformanceTiming.prototype, 'navigationStart').set === undefined",
        "thrown(() => PerformanceTiming.prototype.toJSON.call({})) === 'TypeError'",
        "thrown(() => Object.getOwnPropertyDescriptor(Performance.prototype, 'timing').get.call({})) === 'TypeError'",
        "Math.abs(w.performance.timeOrigin + w.performance.now() - performance.timeOrigin - performance.now()) < 100",
    ]);
}

#[test]
fn observers_watch_their_own_window() {
    all_true(&[
        "(() => { const o = new PerformanceObserver(() => {}); o.observe({ type: 'mark' }); w.performance.mark('a'); performance.mark('b'); \
          return o.takeRecords().map(e => e.name).join() === 'b' })()",
        "(() => { const o = new w.PerformanceObserver(() => {}); o.observe({ type: 'mark', buffered: true }); \
          return o.takeRecords().map(e => e.name).join() === 'a' })()",
    ]);
}

#[test]
fn performance_mark_constructor() {
    all_true(&[
        "PerformanceMark.length === 1 && thrown(() => PerformanceMark('a')) === 'TypeError' && thrown(() => new PerformanceMark()) === 'TypeError'",
        "(() => { const d = { n: [1] }, m = new PerformanceMark('a', { startTime: 5, detail: d }); \
          return m instanceof PerformanceMark && m instanceof PerformanceEntry && m.entryType === 'mark' && m.name === 'a' \
              && m.startTime === 5 && m.duration === 0 && m.detail !== d && m.detail.n[0] === 1 })()",
        "new PerformanceMark('a').detail === null && performance.getEntriesByName('a').length === 0",
        "new w.PerformanceMark('a') instanceof w.PerformanceMark",
        "(() => { class Mine extends PerformanceMark {}; return new Mine('a') instanceof Mine })()",
        "thrown(() => new PerformanceMark('a', { startTime: -1 })) === 'TypeError'",
        "thrown(() => performance.mark('bad', { startTime: -performance.timeOrigin - 1 })) === 'TypeError' \
            && !performance.getEntriesByName('bad').length && performance.mark('bad').startTime >= 0",
        "thrown(() => performance.mark('navigationStart', { startTime: Infinity })) === 'TypeError'",
        "thrown(() => new PerformanceMark('navigationStart', { startTime: -1 })) === 'SyntaxError'",
        "(() => { let log = []; const error = thrown(() => performance.mark('loadEventEnd', { \
          get detail() { log.push('d'); return () => {} }, get startTime() { log.push('t'); return { valueOf() { log.push('v'); return 0 } } } })); \
          return error === 'SyntaxError' && log.join('') === 'dtv' })()",
        "thrown(() => performance.mark('a', 3)) === 'TypeError'",
        "thrown(() => performance.mark('a', { detail: () => 0 })) === 'DataCloneError'",
        "thrown(() => new PerformanceMark('navigationStart')) === 'SyntaxError' && thrown(() => performance.mark('loadEventEnd')) === 'SyntaxError'",
        "thrown(() => new PerformanceMeasure()) === 'TypeError'",
        "Object.getPrototypeOf(PerformanceMeasure.prototype) === PerformanceEntry.prototype",
    ]);
}

#[test]
fn timeline_and_observers_share_the_original_user_timing_entries() {
    all_true(&[
        "(() => { const o = new PerformanceObserver(() => {}); o.observe({ entryTypes: ['mark', 'measure'] }); \
          const m = performance.mark('a', { startTime: 3, detail: [1] }), d = performance.measure('b', { start: 'a', end: 7 }); \
          m.startTime = 20; const same = performance.getEntriesByName('a')[0] === m && performance.getEntriesByType('measure')[0] === d; \
          performance.clearMarks(); performance.clearMeasures(); const records = o.takeRecords(); \
          return same && records[0] === m && records[1] === d && m.startTime === 3 && d.duration === 4 })()",
        "(() => { const m = performance.mark('c', { detail: 4 }); Object.defineProperty(m, 'entryType', { value: 'measure' }); \
          const get = Object.getOwnPropertyDescriptor(PerformanceMeasure.prototype, 'detail').get; \
          return m.detail === 4 && thrown(() => get.call(m)) === 'TypeError' })()",
        "(() => { const m = w.performance.mark('x'); return w.performance.getEntriesByName('x')[0] === m })()",
    ]);
}

#[test]
fn performance_measure_options_and_errors() {
    all_true(&[
        "performance.mark('s', { startTime: 10 }) && performance.mark('e', { startTime: 25 }) && true",
        "(() => { const m = performance.measure('m', 's', 'e'); return m instanceof PerformanceMeasure && m instanceof PerformanceEntry \
          && m.startTime === 10 && m.duration === 15 && m.detail === null })()",
        "(() => { const m = performance.measure('m', { start: 's', duration: 3, detail: [7] }); return m.startTime === 10 && m.duration === 3 && m.detail[0] === 7 })()",
        "(() => { const m = performance.measure('m', { end: 'e', duration: 5 }); return m.startTime === 20 && m.duration === 5 })()",
        "(() => { const m = performance.measure('m', { start: 4, end: 9 }); return m.startTime === 4 && m.duration === 5 })()",
        "(() => { const m = performance.measure('m', undefined, 'e'); return m.startTime === 0 && m.duration === 25 })()",
        "(() => { const m = performance.measure('m', 'navigationStart', 's'); return m.startTime === 0 && m.duration === 10 })()",
        "performance.measure('m', {}).startTime === 0",
        "thrown(() => performance.measure('m', { start: 1 }, 'e')) === 'TypeError'",
        "thrown(() => performance.measure('m', { detail: 1 })) === 'TypeError'",
        "thrown(() => performance.measure('m', { start: 1, end: 2, duration: 1 })) === 'TypeError'",
        "thrown(() => performance.measure('m', { start: -1 })) === 'TypeError'",
        "thrown(() => performance.measure('m', 'absent')) === 'SyntaxError'",
        "thrown(() => performance.measure('m', 'unloadEventStart')) === 'InvalidAccessError'",
    ]);
}

#[test]
fn screen_attributes_are_readonly_getters() {
    all_true(&[
        "['width', 'height', 'availWidth', 'availHeight', 'availLeft', 'availTop', 'colorDepth', 'pixelDepth', 'isExtended', 'orientation'] \
          .every(k => { const d = Object.getOwnPropertyDescriptor(Screen.prototype, k); \
          return typeof d.get === 'function' && d.set === undefined && d.enumerable && d.configurable && !Object.hasOwn(screen, k) })",
        "screen.colorDepth === 24 && screen.pixelDepth === 24 && screen.availTop === 25 && screen.isExtended === false && screen.width >= 480",
        "(() => { screen.colorDepth = 8; return screen.colorDepth === 24 })()",
        "w.screen.colorDepth === 24 && Object.getOwnPropertyDescriptor(w.Screen.prototype, 'width').get.call(screen) === screen.width",
        "thrown(() => Screen.prototype.width) === 'TypeError'",
    ]);
}

#[test]
fn network_information_is_an_event_target() {
    let config = RuntimeConfig { wire_profile: WireProfile::ChromiumMacOs, ..RuntimeConfig::default() };
    all_true_with(config, &[
        "navigator.connection instanceof NetworkInformation && navigator.connection instanceof EventTarget",
        "w.navigator.connection !== navigator.connection && w.navigator.connection instanceof w.EventTarget",
        "['effectiveType', 'downlink', 'rtt', 'saveData', 'type'].every(k => { const d = Object.getOwnPropertyDescriptor(NetworkInformation.prototype, k); \
          return typeof d.get === 'function' && d.set === undefined && d.enumerable && d.configurable })",
        "[navigator.connection.effectiveType, navigator.connection.downlink, navigator.connection.rtt, navigator.connection.saveData, navigator.connection.type].join() === '4g,10,50,false,wifi'",
        "(() => { const c = navigator.connection, seen = []; c.addEventListener('change', () => seen.push('parent')); \
          w.navigator.connection.addEventListener('change', () => seen.push('frame')); c.onchange = () => seen.push('on'); \
          c.dispatchEvent(new Event('change')); return seen.join() === 'parent,on' && typeof c.onchange === 'function' })()",
        "thrown(() => NetworkInformation.prototype.rtt) === 'TypeError'",
    ]);
}

#[test]
fn a_frame_window_reaches_its_parent_as_its_window_proxy() {
    all_true(&[
        "['window', 'self', 'globalThis', 'frames', 'this'].every(k => w.eval(k) === w)",
        "w.eval('window === this && self === globalThis')",
        "(() => { w.eval('function me() { return window }'); return w.me() === w })()",
        "w.eval === w.eval && w.eval('1 + 1') === 2",
        "(() => { w.eval('let kept = 5'); w.eval('var shared = 6'); return w.shared === 6 })()",
        "w.navigator.clipboard !== navigator.clipboard && w.navigator.clipboard instanceof w.Clipboard",
        "w.navigator.locks instanceof w.LockManager && w.navigator.permissions instanceof w.Permissions",
    ]);
}
