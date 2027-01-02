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
    check(&mut page, checks);
}

fn check(page: &mut PageSession, checks: &[&str]) {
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
fn largest_text_paint_is_buffered_for_observers_and_uses_visible_geometry() {
    let mut page = PageSession::with_transport(Size::new(480., 320.), RuntimeConfig::default(), MockTransport::default());
    let html = "<body><p id=small>A</p><p id=large>Visible text</p>
        <div style='overflow:hidden;height:0'>More text than the measured block</div>
        <p style='opacity:0'>Even more text than the measured block</p><iframe></iframe>";
    page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    check(&mut page, &[
        "(() => { const o = new PerformanceObserver(() => {}); o.observe({type:'largest-contentful-paint', buffered:true});
            const e = o.takeRecords().pop();
            return e instanceof LargestContentfulPaint && e.element === large && e.id === 'large' && e.size > 0 &&
                e.renderTime === e.startTime && e.loadTime === 0 && e.url === '' &&
                e.navigationId === performance.getEntriesByType('navigation')[0].navigationId })()",
        "performance.getEntriesByType('largest-contentful-paint').length === 0",
    ]);
}

#[test]
fn animation_frames_have_document_counters_and_tree_order() {
    let mut page = PageSession::with_transport(Size::new(480., 320.), RuntimeConfig::default(), MockTransport::default());
    page.handle_command(PageCommand::LoadHtml {
        base_url: "https://timing.test/".into(),
        html: "<body><iframe></iframe><script>
            var calls = [], last = frames[0], first = document.createElement('iframe');
            document.body.prepend(first);
            var ids = [last.requestAnimationFrame(() => calls.push('last')),
                first.contentWindow.requestAnimationFrame(() => calls.push('first')),
                requestAnimationFrame(() => calls.push('parent'))];
            clearTimeout(setTimeout(() => {}, 10));
            ids.push(requestAnimationFrame(() => calls.push('again')));
            last.cancelAnimationFrame(2);
        </script>".into(),
    }, &mut FixedTextMeasurer);
    page.advance_time(std::time::Duration::from_millis(17), true, &mut FixedTextMeasurer);
    check(&mut page, &["ids.join() === '1,1,1,2'", "calls.join() === 'parent,again,first,last'"]);
}

#[test]
fn epoch_and_monotonic_clocks_in_new_windows() {
    let config = RuntimeConfig { deterministic_clock: true, ..Default::default() };
    let mut page = PageSession::with_transport(Size::new(480., 320.), config, MockTransport::default());
    page.handle_command(PageCommand::LoadHtml {
        base_url: "https://timing.test/".into(),
        html: "<body><iframe></iframe><iframe srcdoc='<p>frame</p>'></iframe>".into(),
    }, &mut FixedTextMeasurer);
    check(&mut page, &[
        "performance.timeOrigin > 1e12 && performance.now() === 0 && performance.timeOrigin === Date.now()",
        "w.performance.timeOrigin === performance.timeOrigin && w.performance.now() === 0",
        "w.performance.timing.navigationStart === Date.now() && w.performance.timing.fetchStart === Date.now()",
        "w.performance.mark('zero', { startTime: w.performance.timing.navigationStart - w.performance.timeOrigin }).startTime === 0",
        "thrown(() => performance.mark('negative', { startTime: -Date.now() })) === 'TypeError'",
    ]);
    page.advance_time(std::time::Duration::from_micros(7125), false, &mut FixedTextMeasurer);
    check(&mut page, &[
        "performance.now() === 7.125 && w.performance.now() === 7.125 && Date.now() === performance.timeOrigin + 7",
        "(() => { const frame = document.createElement('iframe'); document.body.appendChild(frame); \
          const p = frame.contentWindow.performance; return p.timeOrigin === performance.timeOrigin + 7 \
            && p.now() === 0.125 && p.timing.navigationStart === Date.now() })()",
        "(() => { const p = document.querySelectorAll('iframe')[1].contentWindow.performance; \
          return p.timeOrigin > 1e12 && Math.abs(p.timeOrigin + p.now() - Date.now()) < 1 \
            && p.timeOrigin === p.timing.navigationStart && p.getEntriesByType('navigation')[0].name === 'about:srcdoc' })()",
        "(() => { const child = frames[1]; return performance.getEntriesByType.call(child.performance, 'navigation')[0] instanceof child.PerformanceNavigationTiming })()",
        "['fetchStart','responseStart','responseEnd','domLoading','domInteractive','domContentLoadedEventStart', \
          'domContentLoadedEventEnd','domComplete','loadEventStart','loadEventEnd'].every(k => \
          performance.timing[k] > 1e12 && performance.measure('elapsed', 'navigationStart', k).duration === \
          performance.timing[k] - performance.timing.navigationStart && thrown(() => performance.mark(k)) === 'SyntaxError')",
    ]);
    // A window made 7.75 ms in: its time origin is the millisecond that falls in, and so is its
    // legacy navigation start. Its clock and its parent's still tell the same time.
    page.advance_time(std::time::Duration::from_micros(625), false, &mut FixedTextMeasurer);
    check(&mut page, &[
        "(() => { const frame = document.createElement('iframe'); document.body.appendChild(frame); \
          const p = frame.contentWindow.performance, start = p.timing.navigationStart; \
          return p.timeOrigin === performance.timeOrigin + 7 && start === p.timeOrigin \
            && p.timeOrigin + p.now() === performance.timeOrigin + performance.now() && start === Date.now() && p.timing.fetchStart >= start })()",
    ]);
}

/// Real clocks start anywhere in a millisecond, so this loads many pages: what `Date.now()` and
/// `navigationStart` are past the time origin is always a time a mark takes.
#[test]
fn epoch_times_never_precede_the_time_origin() {
    for _ in 0..20 {
        let mut page = PageSession::with_transport(Size::new(480., 320.), RuntimeConfig::default(), MockTransport::default());
        page.handle_command(PageCommand::LoadHtml {
            base_url: "https://timing.test/".into(), html: "<body><iframe></iframe>".into(),
        }, &mut FixedTextMeasurer);
        check(&mut page, &[
            "[performance, w.performance].every(p => Date.now() - p.timeOrigin >= 0 && Number.isInteger(p.timeOrigin) \
                && p.mark('now', { startTime: Date.now() - p.timeOrigin }).startTime >= 0 \
                && p.mark('start', { startTime: p.timing.navigationStart - p.timeOrigin }).startTime === 0)",
            "(() => { const at = performance.timeOrigin + performance.now(); return at <= Date.now() + 1 && Date.now() - at < 1000 })()",
        ]);
    }
}

#[test]
fn iframe_time_origin_includes_the_network_navigation() {
    use makepad_web_net::{RawHttpResponse, Url};
    use std::time::Duration;
    let mut transport = MockTransport::default();
    let mut response = RawHttpResponse::new(200, b"<!doctype html><title>child</title>".to_vec());
    response.headers.push(("Content-Type".into(), "text/html".into()));
    transport.insert("GET", &Url::parse("https://timing.test/child").unwrap(), response);
    let config = RuntimeConfig { deterministic_clock: true, ..Default::default() };
    let mut page = PageSession::with_transport(Size::new(480., 320.), config, transport);
    page.handle_command(PageCommand::LoadHtml {
        base_url: "https://timing.test/".into(),
        html: "<body><iframe src=/child></iframe>".into(),
    }, &mut FixedTextMeasurer);
    page.advance_time(Duration::from_millis(50), false, &mut FixedTextMeasurer);
    // It returns once idle; a cold JIT needs more than a second to get there.
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(20));
    check(&mut page, &[
        "w.document.title === 'child'",
        "w.performance.timeOrigin === performance.timeOrigin",
        "w.performance.now() === performance.now() && w.performance.now() >= 50",
    ]);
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
        "w.performance.getEntriesByType.call(performance, 'navigation')[0] instanceof PerformanceNavigationTiming",
        "w.performance.timeOrigin >= performance.timeOrigin",
        "[performance, w.performance].every(p => p.timeOrigin > 1e12 && Number.isInteger(p.timeOrigin) \
            && p.timing.navigationStart === p.timeOrigin && p.now() >= 0)",
        "Object.getOwnPropertyDescriptor(Performance.prototype, 'navigation').get.call(w.performance) === w.performance.navigation",
        "thrown(() => Object.getOwnPropertyDescriptor(Performance.prototype, 'navigation').get.call({})) === 'TypeError'",
        "thrown(() => PerformanceNavigation.prototype.type) === 'TypeError' && thrown(() => PerformanceNavigation.prototype.toJSON.call({})) === 'TypeError'",
        "(() => { const m = performance.mark.call(w.performance, 'x2', { startTime: 0, detail: [2] }); \
          const d = performance.measure.apply(w.performance, ['m2', { start: 'x2', end: 3, detail: { n: 1 } }]); \
          return m instanceof w.PerformanceMark && m.detail instanceof w.Array && d instanceof w.PerformanceMeasure \
            && d.detail instanceof w.Object && d.duration === 3 && w.performance.getEntriesByName('m2')[0] === d })()",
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
        "[window, w].every(win => { const types = win.PerformanceObserver.supportedEntryTypes; \
          return types instanceof win.Array && Object.isFrozen(types) && types.includes('mark') && types.includes('measure') \
            && types === win.PerformanceObserver.supportedEntryTypes })",
        "Object.isFrozen(w.navigator.languages) && w.navigator.languages !== navigator.languages \
          && w.navigator.languages[0] === navigator.language",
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
        "PerformanceObserver.prototype.observe.length === 0",
        "thrown(() => new PerformanceObserver(() => {}).observe({entryTypes: 'mark'})) === 'TypeError'",
        "thrown(() => new PerformanceObserver(() => {}).observe({entryTypes: ['mark'], buffered: true})) === 'TypeError'",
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
fn performance_entry_attributes_and_observers_use_the_original_values() {
    let config = RuntimeConfig { deterministic_clock: true, ..Default::default() };
    let mut page = PageSession::with_transport(Size::new(480., 320.), config, MockTransport::default());
    page.handle_command(PageCommand::LoadHtml {
        base_url: "https://timing.test/".into(),
        html: "<body><iframe></iframe><script>
            var observed, drops;
            new PerformanceObserver((list, obs, options) => {
                observed = list; drops = options.droppedEntriesCount;
            }).observe({ entryTypes: ['mark', 'measure'] });
            var mark = performance.mark('later', { startTime: 9 });
            Object.defineProperty(mark, 'name', { value: 'shadow' });
            mark.extra = true;
            var measure = performance.measure('earlier', { start: 5, end: 'later' });
        </script>".into(),
    }, &mut FixedTextMeasurer);
    page.advance_time(std::time::Duration::ZERO, false, &mut FixedTextMeasurer);
    check(&mut page, &[
        "drops === 0 && mark.navigationId > 0 && measure.toJSON().navigationId === mark.navigationId",
        "['name','entryType','startTime','duration','navigationId'].every(key => { \
          const d = Object.getOwnPropertyDescriptor(PerformanceEntry.prototype, key); \
          return d.enumerable && !d.set && d.get.call(measure) === measure[key] && thrown(() => d.get.call({})) === 'TypeError' })",
        "thrown(() => PerformanceEntry.prototype.toJSON.call(Object.create(PerformanceEntry.prototype))) === 'TypeError'",
        "mark.toJSON().name === 'later' && !('extra' in mark.toJSON()) && measure.toJSON().duration === 4",
        "observed.getEntries()[0] === measure && observed.getEntriesByName('later', 'mark')[0] === mark \
          && observed.getEntriesByType('mark')[0] === mark && observed.getEntriesByName('shadow').length === 0",
        "thrown(() => observed.getEntriesByName()) === 'TypeError' && thrown(() => observed.getEntriesByType()) === 'TypeError'",
        "(() => { const n = performance.getEntriesByType('navigation')[0]; const json = n.toJSON(); \
          return json.entryType === 'navigation' && json.type === n.type && json.responseEnd === n.responseEnd })()",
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
        "(() => { const log = [], detail = { n: [1] }; const m = performance.measure('steps', { detail, \
          get duration() { return { valueOf() { log.push('d'); return 3 } } }, \
          get end() { log.push('e'); return { toString() { log.push('v'); return 'e' } } }, get start() { log.push('s') } }); \
          detail.n[0] = 9; return log.join('') === 'devs' && m.startTime === 22 && m.duration === 3 && m.detail.n[0] === 1 })()",
        "thrown(() => performance.measure('m', { duration: Infinity, get end() { throw Error() } })) === 'TypeError'",
        "thrown(() => performance.measure('m', { end: NaN, get start() { throw Error() } })) === 'TypeError'",
        "(() => { performance.clearMeasures('m'); performance.clearMarks('s'); return !performance.getEntriesByName('s').length \
          && !performance.getEntriesByName('m').length && performance.getEntriesByName('e', 'mark').length === 1 \
          && performance.getEntriesByName('steps', 'measure').length === 1 })()",
        "['getEntriesByType','getEntriesByName','setResourceTimingBufferSize'].every(key => thrown(() => performance[key]()) === 'TypeError')",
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
fn the_screen_holds_the_window_at_every_viewport_size() {
    for (width, height) in [(800., 600.), (1280., 840.), (1280., 1280.), (1920., 1080.)] {
        let mut page = PageSession::with_transport(Size::new(width, height), RuntimeConfig::default(), MockTransport::default());
        let load = PageCommand::LoadHtml { base_url: "https://example.com/".into(), html: "<body><iframe></iframe>".into() };
        page.handle_command(load, &mut FixedTextMeasurer);
        let viewport = format!("innerWidth === {width} && innerHeight === {height}");
        check(&mut page, &[
            &viewport,
            "outerWidth >= innerWidth && outerHeight >= innerHeight && screen.width >= outerWidth && screen.height >= outerHeight",
            "screen.availLeft >= 0 && screen.availTop >= 0 && screen.availLeft + screen.availWidth <= screen.width \
              && screen.availTop + screen.availHeight <= screen.height",
            "screenX >= screen.availLeft && screenY >= screen.availTop && screenX + outerWidth <= screen.availLeft + screen.availWidth \
              && screenY + outerHeight <= screen.availTop + screen.availHeight && screenY + outerHeight <= screen.height",
            "screenX === screenLeft && screenY === screenTop && screen.width >= 1440 && screen.height >= 900",
        ]);
    }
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
