#![forbid(unsafe_code)]
//! Pages on their sites' threads: moving between sites, busy and broken sites, closing tabs.

use super::tests::wait_for;
use super::*;
use crate::webview::WebView;
use makepad_web_runtime::{FaviconImage, ResourceOp, RuntimeEvent, SiteError, SiteEvent, SiteReply};
use std::collections::HashSet;
use std::time::Instant;

/// A page area on the native engine; every site's thread ends with the test.
fn with_native(f: impl FnOnce(&mut Cx, &mut WebView)) {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    app.with_webview(&mut cx, |cx, view| {
        view.native = Some(NativeBackend::new_with_profile_dir(view.widget_uid(), false, None));
        f(cx, view);
        view.shutdown_all(cx);
    }).unwrap();
}

fn load(cx: &mut Cx, view: &mut WebView, id: TabId, base_url: &str, html: &str) {
    let native = view.native.as_mut().unwrap();
    let command = wt::PageCommand::LoadHtml { base_url: base_url.into(), html: html.into() };
    native.command(cx, &mut view.native_surface, id, command);
}

fn chrome(tab_id: u64, title: &str) -> SiteEvent {
    SiteEvent::ChromeSnapshot { tab_id, url: "https://one.test/".into(), title: title.into(), loading: false,
        can_go_back: false, can_go_forward: false, stats: PageStats::default() }
}

#[test]
fn cross_site_loads_move_the_tab_and_drop_the_old_pages_news() {
    with_native(|cx, view| {
        let a = view.new_tab(cx, "about:blank", true);
        let b = view.new_tab(cx, "about:blank", false);
        load(cx, view, a, "https://one.test/", "<title>one</title>");
        load(cx, view, b, "https://one.test/b", "<p>b</p>");
        let (one, two) = (SiteKey::from_url("https://one.test/"), SiteKey::from_url("https://two.test/"));
        let native = view.native.as_mut().unwrap();
        assert_eq!(native.tabs[&a].site_key, one);
        assert_eq!(native.transports[&one].tabs, HashSet::from([a, b]), "same-site tabs share one thread");
        assert_eq!(native.transports.len(), 1, "the blank pages' own threads ended when their tabs moved");
        let first = native.tabs[&a].wire_id;

        load(cx, view, a, "https://two.test/", "<title>two</title>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let second = native.tabs[&a].wire_id;
        assert_eq!(native.tabs[&a].site_key, two);
        assert_ne!(second, first, "the moved page has a new wire");
        assert!(!native.wire_to_tab.contains_key(&first), "the old page's wire is gone");
        assert_eq!(native.transports[&one].tabs, HashSet::from([b]), "the other tab stays on its site");
        assert_eq!(native.tabs[&a].chrome.title, "two");
        native.site_event(cx, surface, &one, chrome(first, "late news of the old page"));
        native.site_event(cx, surface, &one, chrome(second, "the right wire from the wrong site"));
        assert_eq!(native.tabs[&a].chrome.title, "two", "news the tab no longer shows is dropped");

        load(cx, view, a, "https://one.test/again", "<title>again</title>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let third = native.tabs[&a].wire_id;
        assert!(third != first && third != second, "coming back is a new page, never the old wire");
        assert_eq!(native.transports[&one].tabs, HashSet::from([a, b]));
        assert!(!native.transports.contains_key(&two), "the emptied site's thread was retired");
        assert_eq!(native.tabs[&a].chrome.title, "again");
        native.site_event(cx, surface, &one, chrome(first, "the first page, back from the dead"));
        assert_eq!(native.tabs[&a].chrome.title, "again", "an old wire of the same site stays dead");
    });
}

#[test]
fn a_page_stuck_in_script_never_blocks_the_ui_or_other_sites() {
    with_native(|cx, view| {
        let busy = view.new_tab(cx, "about:blank", true);
        let calm = view.new_tab(cx, "about:blank", false);
        load(cx, view, busy, "https://busy.test/", "<p>busy</p>");
        load(cx, view, calm, "https://calm.test/", "<p>needle and needle</p>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.settle_each_turn = false;
        // An endless script would hold the UI forever if anything here waited on its site.
        native.eval_js(cx, surface, busy, "for (;;) {}".into());
        native.input(cx, surface, wt::WebInputEvent::MouseMove { x: 5., y: 5. });
        native.drain_events(cx, surface);
        native.render_frame(cx, surface, 1);

        let found = native.query_tab(calm, SiteQuery::FindInPage { query: "needle".into() }, PAGE_TIMEOUT);
        assert!(matches!(&found, Ok(SiteReply::FindInPage(rects)) if !rects.is_empty()), "another site answers: {found:?}");
        let (bound, asked) = (Duration::from_millis(250), Instant::now());
        assert_eq!(native.query_tab(busy, SiteQuery::A11yPageState, bound).err(), Some(SiteError::Timeout));
        assert!(asked.elapsed() < Duration::from_secs(5), "a busy site's query is bounded");
        assert_eq!(native.query_tab(busy, SiteQuery::A11yPageState, bound).err(), Some(SiteError::Busy),
            "and then fails at once until the site has news");
        native.terminate_site(cx, surface, busy);
        assert_eq!(native.site_status(busy).as_deref(), Some("Page terminated while unresponsive"));
        assert!(native.query_tab(calm, SiteQuery::A11yPageState, PAGE_TIMEOUT).is_ok(), "the calm site keeps running");
    });
}

#[test]
fn closing_a_sites_last_tab_retires_its_thread() {
    with_native(|cx, view| {
        let a = view.new_tab(cx, "about:blank", true);
        let b = view.new_tab(cx, "about:blank", false);
        load(cx, view, a, "https://shared.test/a", "<p>a</p>");
        load(cx, view, b, "https://shared.test/b", "<p>b</p>");
        let key = SiteKey::from_url("https://shared.test/");
        let native = view.native.as_mut().unwrap();
        let wire = native.tabs[&a].wire_id;
        let pending = native.alloc_req(a);

        view.close_tab(cx, a);
        let native = view.native.as_ref().unwrap();
        assert!(!native.tabs.contains_key(&a) && !native.wire_to_tab.contains_key(&wire), "the tab and its wire are gone");
        assert!(!native.replies.contains_key(&pending), "its unanswered requests are dropped");
        assert_eq!(native.transports[&key].tabs, HashSet::from([b]), "the site keeps running for its other tab");
        assert!(native.query_tab(b, SiteQuery::A11yPageState, PAGE_TIMEOUT).is_ok());

        view.close_tab(cx, b);
        assert!(!view.native.as_ref().unwrap().transports.contains_key(&key), "the last tab's close retires the thread");
    });
}

#[test]
fn a_crashed_or_stuck_site_is_contained_and_reload_recovers_it() {
    with_native(|cx, view| {
        let stuck = view.new_tab(cx, "about:blank", true);
        let other = view.new_tab(cx, "about:blank", false);
        load(cx, view, other, "https://safe.test/", "<p>safe</p>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let key = native.tabs[&stuck].site_key.clone();
        assert!(key.0.starts_with("opaque:"), "a blank page has a thread of its own: {}", key.0);

        native.site_event(cx, surface, &key, SiteEvent::Crashed { tab_id: 0, reason: "test fault".into() });
        assert_eq!(native.site_status(stuck).as_deref(), Some("Page crashed — test fault"));
        assert!(!native.transports.contains_key(&key), "the crashed site's thread is retired");
        assert!(matches!(native.query_tab(stuck, SiteQuery::A11yPageState, TOOL_TIMEOUT), Err(SiteError::Crashed(_))));
        assert!(native.query_tab(other, SiteQuery::A11yPageState, PAGE_TIMEOUT).is_ok(), "the other site keeps running");

        // Reload starts a fresh thread; this one reports a stuck turn quickly.
        native.unresponsive_threshold = Duration::from_millis(200);
        native.command(cx, surface, stuck, wt::PageCommand::Reload);
        assert_eq!(native.site_status(stuck), None, "reload recovers the crashed page");
        assert!(native.query_tab(stuck, SiteQuery::A11yPageState, PAGE_TIMEOUT).is_ok());

        native.settle_each_turn = false;
        native.eval_js(cx, surface, stuck, "for (;;) {}".into());
        wait_for(cx, native, surface, "the watchdog", |n| n.tabs[&stuck].unresponsive_ms.is_some());
        assert!(native.tabs[&other].unresponsive_ms.is_none(), "other sites are not affected");
        view.after_native(cx);
        let info = view.active_status_info();
        assert_eq!(info.site_status.as_deref(), Some("Page unresponsive — click Stop to terminate"));
        assert!(info.loading, "the stuck page shows as loading so Stop is offered");

        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.command(cx, surface, stuck, wt::PageCommand::Stop);
        assert_eq!(native.site_status(stuck).as_deref(), Some("Page terminated while unresponsive"));
        native.settle_each_turn = true;
        native.command(cx, surface, stuck, wt::PageCommand::Reload);
        assert_eq!(native.site_status(stuck), None);
        assert!(native.query_tab(stuck, SiteQuery::A11yPageState, PAGE_TIMEOUT).is_ok(), "the page runs again");
    });
}

#[test]
fn dead_site_replacement_never_orphans_sibling_tabs_and_retry_blocks_overtaking_queries() {
    with_native(|cx, view| {
        let a = view.new_tab(cx, "about:blank", true);
        let b = view.new_tab(cx, "about:blank", false);
        load(cx, view, a, "https://shared-crash.test/a", "<p>a</p>");
        load(cx, view, b, "https://shared-crash.test/b", "<p>b</p>");
        let key = SiteKey::from_url("https://shared-crash.test/");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;

        // Kill the shared transport before UI drains its Crashed event, then reload tab `a`.
        native.transports[&key].transport.terminate();
        native.command(cx, surface, a, wt::PageCommand::Reload);
        assert_eq!(native.site_status(a), None, "reloaded tab starts on a fresh site transport");
        assert!(native.tabs[&b].crashed.is_some(), "sibling tab is marked crashed instead of orphaned");
        assert!(native.query_tab(a, SiteQuery::A11yPageState, PAGE_TIMEOUT).is_ok());

        // Reloading the sibling tab recovers it onto the live shared transport cleanly.
        native.command(cx, surface, b, wt::PageCommand::Reload);
        assert_eq!(native.site_status(b), None);
        assert!(native.query_tab(b, SiteQuery::A11yPageState, PAGE_TIMEOUT).is_ok());

        // A queued command in `tab.retry` blocks queries from overtaking it.
        native.settle_each_turn = false;
        let wire_a = native.tabs[&a].wire_id;
        native.tabs.get_mut(&a).unwrap().retry.push_back(SiteCommand::SetVisible { tab_id: wire_a, visible: true });
        assert_eq!(native.query_tab(a, SiteQuery::A11yPageState, TOOL_TIMEOUT).err(), Some(SiteError::Busy));
        native.retry_sends();
        assert!(native.tabs[&a].retry.is_empty());
        assert!(native.query_tab(a, SiteQuery::A11yPageState, PAGE_TIMEOUT).is_ok());
    });
}

/// A page of 400 shaded rows, 40 px each, under `head`, shown and settled; its frame must be
/// one the compositor can scroll by itself.
fn scroll_page(cx: &mut Cx, view: &mut WebView, head: &str) -> TabId {
    let id = view.new_tab(cx, "about:blank", true);
    let rows = "<div class=r>row</div>".repeat(400);
    load(cx, view, id, "https://scroll.test/", &format!("<style>body{{margin:0}}.r{{height:40px;background:#eee}}</style>{head}{rows}"));
    view.native.as_mut().unwrap().settle_idle(cx, &mut view.native_surface, id, Duration::from_secs(2));
    let frame = view.native_surface.compositor().committed.as_ref().map(|f| (f.can_shift_scroll, f.viewport, f.overscan_rect));
    assert!(frame.is_some_and(|(shift, view, rect)| shift && rect.height > view.height), "a shiftable frame wider than its viewport: {frame:?}");
    id
}

/// The root scroll of the list the surface shows (CSS px at 100%).
fn shown(surface: &WebSurface) -> f32 {
    makepad_web_renderer::web_surface::scroll_offset_of(surface.display_list().unwrap()).y
}

fn page_logged(native: &NativeBackend, id: TabId, text: &str) -> bool {
    native.tabs[&id].log.iter().any(|e| e.from_page && e.text.as_ref() == text)
}

/// The page's answer to `expr`, logged by its console (the turn settles).
fn ask(cx: &mut Cx, native: &mut NativeBackend, surface: &mut WebSurface, id: TabId, expr: &str) -> String {
    native.eval_js(cx, surface, id, format!("console.log({expr})"));
    native.tabs[&id].log.iter().rev().find(|e| e.from_page).map(|e| e.text.to_string()).unwrap_or_default()
}

/// Whether the shown list paints a row (a shaded 40 px band) under the viewport's top and
/// bottom edges at the scroll it is shown at: content, read from the list, not its window.
fn paints_viewport(surface: &WebSurface) -> bool {
    let list = surface.display_list().unwrap();
    let top = shown(surface);
    let row_at = |y: f32| list.items.iter().any(|item| matches!(item,
        wt::DisplayItem::FillRect { rect, .. } if rect.height <= 40.0 && rect.y <= y && rect.bottom() > y));
    row_at(top) && row_at(top + list.viewport.height - 1.0)
}

/// Prints p50/p95/p99 of `ticks` in µs.
fn report(what: &str, ticks: &[Duration]) {
    let mut ns: Vec<u128> = ticks.iter().map(|t| t.as_nanos()).collect();
    ns.sort_unstable();
    let at = |p: usize| ns[(ns.len() - 1) * p / 100] as f64 / 1000.0;
    println!("{what}: n={} p50={:.2}us p95={:.2}us p99={:.2}us max={:.2}us", ns.len(), at(50), at(95), at(99), at(100));
}

/// Takes the site's news one event at a time until `done`, checking `each` after every one.
fn pump(cx: &mut Cx, native: &mut NativeBackend, surface: &mut WebSurface, id: TabId,
    done: impl Fn(&WebSurface) -> bool, each: impl Fn(&WebSurface)) {
    let (key, start) = (native.tabs[&id].site_key.clone(), Instant::now());
    while !done(surface) {
        assert!(start.elapsed() < Duration::from_secs(5), "timed out waiting for the site");
        native.retry_sends();
        match native.transports.get(&key).and_then(|e| e.transport.try_recv()) {
            Some(event) => { native.site_event(cx, surface, &key, event); each(surface); }
            None => std::thread::sleep(Duration::from_millis(1)),
        }
    }
}

/// While the page's script holds its site for 200 ms (the site answers no question), every
/// 120 Hz wheel moves the shown list at once, in place, the stalled site acknowledging none; a
/// frame the page made before them shows at the compositor's scroll, and the site takes the
/// newest scroll when it is free, the view never moving back. Then 3,500 px more at 120 Hz,
/// with the site refilling, never shows a viewport the list does not paint.
#[test]
fn compositor_scrolls_at_120hz_while_js_blocked_200ms() {
    with_native(|cx, view| {
        let id = scroll_page(cx, view, "");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.settle_each_turn = false;
        native.eval_js(cx, surface, id, "const t = Date.now(); while (Date.now() - t < 200) {} console.log('unblocked')".into());
        let (key, wire) = (native.tabs[&id].site_key.clone(), native.tabs[&id].wire_id);
        let probe = native.transports[&key].transport.query_sync(wire, SiteQuery::A11yPageState, Duration::from_millis(30));
        assert!(matches!(probe, Err(SiteError::Timeout)), "the site is held in the script: {probe:?}");
        let (list, mut ticks) = (Rc::as_ptr(surface.display_list().unwrap()), Vec::new());
        for tick in 1..=24u64 {
            let at = Instant::now();
            native.wheel_scroll(cx, surface, 200., 300., 0., 10.);
            ticks.push(at.elapsed());
            native.drain_events(cx, surface);
            let c = surface.compositor();
            assert_eq!((c.latest_scroll_seq, shown(surface), c.committed.as_ref().unwrap().ack_scroll_seq), (tick, 10. * tick as f32, 0),
                "tick {tick} shows at once, the stalled site acknowledging nothing");
        }
        assert!(!page_logged(native, id, "unblocked"), "every wheel ran while the script held the site");
        report("wheel during the 200 ms JS stall", &ticks);
        // The first wheel may compile its code under the JIT; every later one fits a 120 Hz frame.
        let worst = ticks[1..].iter().max().copied().unwrap_or_default();
        assert!(worst < Duration::from_micros(8_333), "each wheel fits a 120 Hz frame: worst {worst:?}");
        assert_eq!(Rc::as_ptr(surface.display_list().unwrap()), list, "the shown list scrolled in place, never copied");
        let c = surface.compositor();
        assert_eq!((c.async_scroll_hits, c.fallback_scroll_hits), (24, 0), "all on the compositor");

        // A frame the page committed before the wheels arrives late: shown at 240, not at its own 0.
        let mut late = native.tabs[&id].latest_frame.clone().unwrap();
        (late.scroll_offset, late.display_list) = (wt::Point::ZERO, Arc::new((*late.display_list).clone()));
        native.site_event(cx, surface, &key, SiteEvent::Frame(late));
        assert_eq!(shown(surface), 240., "a late commit never snaps the view back");

        pump(cx, native, surface, id, |s| s.compositor().committed.as_ref().is_some_and(|f| f.ack_scroll_seq == 24),
            |s| assert_eq!(shown(s), 240., "the view holds while the site catches up"));
        assert_eq!(surface.compositor().committed.as_ref().unwrap().scroll_offset.y, 240., "the site took the newest scroll");
        native.settle_tab(cx, surface, id);
        assert!(page_logged(native, id, "unblocked"));

        // 3,500 px at 120 Hz, the UI taking the site's news every frame as its loop does.
        let (start, mut ticks) = (Instant::now(), Vec::new());
        for tick in 1..=140u32 {
            let at = Instant::now();
            native.wheel_scroll(cx, surface, 200., 300., 0., 25.);
            ticks.push(at.elapsed());
            native.drain_events(cx, surface);
            assert!(paints_viewport(surface), "tick {tick}: rows under the viewport at {}", shown(surface));
            if let Some(wait) = (start + Duration::from_micros(8_333 * tick as u64)).checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
        }
        report("wheel during a 3,500 px scroll at 120 Hz", &ticks);
        let c = surface.compositor();
        println!("3,500 px scroll: async={} fallback={} shown={} target={}", c.async_scroll_hits - 24, c.fallback_scroll_hits,
            c.displayed_scroll.y, c.local_scroll.y);
        assert_eq!(c.local_scroll.y, 3740., "every wheel counted");
        let latest = c.latest_scroll_seq;
        pump(cx, native, surface, id, |s| s.compositor().committed.as_ref().is_some_and(|f| f.ack_scroll_seq == latest), |_| {});
        native.settle_tab(cx, surface, id);
        assert_eq!((shown(surface), surface.compositor().displayed_scroll.y), (3740., 3740.), "the site caught up");
    });
}

/// The page's own `scrollTo` is the truth once its site has taken every scroll the user made;
/// one the user's later wheel overtook never reaches the screen.
#[test]
fn programmatic_window_scroll_to_takes_effect_when_seq_matches() {
    with_native(|cx, view| {
        let id = scroll_page(cx, view, "");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.wheel_scroll(cx, surface, 200., 300., 0., 120.);
        assert_eq!(surface.compositor().committed.as_ref().unwrap().ack_scroll_seq, 1, "settled: the site took scroll 1");
        native.eval_js(cx, surface, id, "scrollTo(0, 2000)".into());
        assert_eq!((shown(surface), surface.compositor().local_scroll.y), (2000., 2000.), "window.scrollTo shows");

        native.settle_each_turn = false;
        native.eval_js(cx, surface, id, "scrollTo(0, 500)".into());
        native.wheel_scroll(cx, surface, 200., 300., 0., 40.);
        assert_eq!(shown(surface), 2040.);
        pump(cx, native, surface, id, |s| s.compositor().committed.as_ref().is_some_and(|f| f.ack_scroll_seq == 2),
            |s| assert_eq!(shown(s), 2040., "the overtaken scrollTo(0, 500) never shows"));
        assert_eq!(surface.compositor().committed.as_ref().unwrap().scroll_offset.y, 2040.);

        native.settle_each_turn = true;
        native.eval_js(cx, surface, id, "scrollBy(0, -1000)".into());
        assert_eq!((shown(surface), surface.compositor().local_scroll.y), (1040., 1040.), "and the page's next scroll shows again");
    });
}

/// A wheel listener may cancel the wheels over its element, so the page gets those:
/// `preventDefault()` keeps the page still; off the element the compositor scrolls the page.
#[test]
fn non_passive_wheel_listener_dispatches_to_site_for_prevent_default() {
    with_native(|cx, view| {
        let id = scroll_page(cx, view, "<div id=pad style='height:200px'>pad</div><script>
            document.getElementById('pad').addEventListener('wheel', e => { e.preventDefault(); console.log('wheel ' + e.deltaY) });
            </script>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let reach: Vec<_> = surface.compositor().committed.as_ref().unwrap().non_passive_wheel_rects.iter().map(|r| (r.y, r.height)).collect();
        assert_eq!(reach, vec![(0., 200.)], "the frame marks the listener's reach: its element");
        native.wheel_scroll(cx, surface, 100., 100., 0., 40.);
        assert!(page_logged(native, id, "wheel 40"), "the page's listener got the wheel");
        assert_eq!((shown(surface), surface.compositor().local_scroll.y), (0., 0.), "preventDefault() kept the page still");
        native.wheel_scroll(cx, surface, 100., 500., 0., 40.);
        assert_eq!((shown(surface), surface.compositor().local_scroll.y), (40., 40.), "off the listener the compositor scrolled the page");
        let c = surface.compositor();
        assert_eq!((c.async_scroll_hits, c.fallback_scroll_hits, c.latest_scroll_seq), (1, 1, 1), "only the wheel over the element went to the page");
    });
}

/// The site answers at a quarter of the wheel's rate, and still the shown list covers the
/// viewport on every wheel: the site moves its window once half its margin is used.
#[test]
fn preemptive_overscan_refill_prevents_checkerboarding_during_long_scroll() {
    with_native(|cx, view| {
        let id = scroll_page(cx, view, "");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.settle_each_turn = false;
        let mut windows = HashSet::new();
        for tick in 1..=120u32 {
            native.wheel_scroll(cx, surface, 200., 300., 0., 60.);
            let c = surface.compositor();
            let frame = c.committed.as_ref().unwrap();
            assert!(frame.covers(c.local_scroll), "tick {tick}: the shown list covers the viewport at {:?}", c.local_scroll);
            assert!(paints_viewport(surface), "tick {tick}: rows under the viewport at {}", shown(surface));
            windows.insert(frame.overscan_rect.y.to_bits());
            if tick % 4 == 0 { native.settle_tab(cx, surface, id); }
        }
        let c = surface.compositor();
        assert_eq!((c.async_scroll_hits, c.fallback_scroll_hits, c.local_scroll.y), (120, 0, 7200.), "every wheel on the compositor");
        assert!(windows.len() >= 8, "the site moved its window ahead of the scroll: {} windows", windows.len());
        assert_eq!(shown(surface), 7200.);
        // Rows 87 and 88 (3,480..3,560 px) are painted once the view is there.
        native.scroll_page_to(cx, surface, 0., 3500.);
        native.settle_tab(cx, surface, id);
        assert!(shown(surface) == 3500. && paints_viewport(surface), "rows at 3,500 px, painted");
    });
}

/// A wheel over an inner scroller that can still move goes to the page, which scrolls the
/// scroller and leaves the root alone; elsewhere, or once the scroller is at its end, the
/// compositor scrolls the root.
#[test]
fn nested_scroll_container_routes_wheel_without_corrupting_root_scroll() {
    with_native(|cx, view| {
        // Numbered rows, so every scroll of the inner box paints something new.
        let rows: String = (0..50).map(|i| format!("<div style='height:40px'>inner {i}</div>")).collect();
        let id = scroll_page(cx, view, &format!("<div id=inner style='height:200px;overflow:auto'>{rows}</div>"));
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let state = |cx: &mut Cx, native: &mut NativeBackend, surface: &mut WebSurface, want: &str| {
            native.eval_js(cx, surface, id, "console.log(document.getElementById('inner').scrollTop + ',' + scrollY)".into());
            assert!(page_logged(native, id, want), "inner scrollTop, root scrollY = {want}");
            (shown(surface), surface.compositor().local_scroll.y)
        };
        native.wheel_scroll(cx, surface, 100., 100., 0., 40.);
        assert_eq!(state(cx, native, surface, "40,0"), (0., 0.), "the inner scroller took it");
        native.wheel_scroll(cx, surface, 100., 500., 0., 40.);
        assert_eq!(state(cx, native, surface, "40,40"), (40., 40.), "below it the compositor scrolled the root");
        native.wheel_scroll(cx, surface, 100., 100., 0., 40.);
        assert_eq!(state(cx, native, surface, "80,40"), (40., 40.), "the scroller, moved up by the root scroll, still takes it");
        native.wheel_scroll(cx, surface, 100., 100., 0., 4000.);
        assert_eq!(state(cx, native, surface, "1800,40"), (40., 40.), "a long wheel takes the scroller to its end, no further");
        let c = surface.compositor();
        let frame = c.committed.as_ref().map(|f| f.nested_scroll_rects.clone());
        assert_eq!(c.can_async_scroll(100., 100., 0., 40.).map(|(to, _)| to.y), Ok(80.), "the scroller at its end leaves the wheel to the compositor: {frame:?}");
        native.wheel_scroll(cx, surface, 100., 100., 0., 40.);
        assert_eq!(state(cx, native, surface, "1800,80"), (80., 80.), "at its end it passes the wheel to the root");
        let c = surface.compositor();
        assert_eq!((c.async_scroll_hits, c.fallback_scroll_hits), (2, 3));
    });
}

/// A picture the page lets go of stays while the shown frame may draw it: its removal arrives
/// with a frame the compositor defers (behind its scroll, covering nothing near the view), and
/// goes once the site's next frame is installed.
#[test]
fn removed_svg_stays_until_a_frame_without_it_is_installed() {
    with_native(|cx, view| {
        let id = scroll_page(cx, view, "");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.settle_each_turn = false;
        let (key, wire) = (native.tabs[&id].site_key.clone(), native.tabs[&id].wire_id);
        let svg = wt::display_list::SvgHandle(1 << 40);
        surface.resources().put_svg(svg, "<svg xmlns='http://www.w3.org/2000/svg' width='4' height='4'/>").unwrap();
        native.wheel_scroll(cx, surface, 200., 300., 0., 40.);
        let frame = |native: &NativeBackend, dy: f32| {
            let mut f = native.tabs[&id].latest_frame.clone().unwrap();
            (f.overscan_rect.y, f.ack_scroll_seq, f.display_list) = (f.overscan_rect.y + dy, 0, Arc::new((*f.display_list).clone()));
            SiteEvent::Frame(f)
        };
        let (far, near) = (frame(native, 5000.), frame(native, 0.));
        native.site_event(cx, surface, &key, SiteEvent::Resources { tab_id: wire, ops: vec![ResourceOp::RemoveSvg { handle: svg }] });
        native.site_event(cx, surface, &key, far);
        assert!(surface.resources().svg(svg).is_some(), "the shown frame stays, and so does the picture it may draw");
        assert_eq!(native.tabs[&id].deferred_retires.len(), 1);
        native.site_event(cx, surface, &key, near);
        assert!(surface.resources().svg(svg).is_none() && native.tabs[&id].deferred_retires.is_empty(), "gone with the next installed frame");
        assert_eq!(shown(surface), 40., "shown at the compositor's scroll");
    });
}

/// A wheel down over an inner scroller at its top goes to the page; a wheel back up before the
/// page answers must not scroll the root by the scroller's stale offset: it goes to the page
/// too, which takes both, leaving the root where it was.
#[test]
fn rapid_wheel_reversal_over_an_inner_scroller_keeps_the_root_scroll() {
    with_native(|cx, view| {
        let rows: String = (0..50).map(|i| format!("<div style='height:40px'>inner {i}</div>")).collect();
        let id = scroll_page(cx, view, &format!("<div style='height:300px'></div><div id=inner style='height:200px;overflow:auto'>{rows}</div>"));
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.wheel_scroll(cx, surface, 100., 600., 0., 200.);
        assert_eq!(ask(cx, native, surface, id, "inner.scrollTop + ',' + scrollY"), "0,200", "the root took the wheel below the box");
        native.settle_each_turn = false;
        native.wheel_scroll(cx, surface, 100., 150., 0., 40.);
        native.wheel_scroll(cx, surface, 100., 150., 0., -40.);
        let c = surface.compositor();
        assert_eq!((c.pending_wheel_seq, c.local_scroll.y, shown(surface)), (2, 200., 200.), "both wheels went to the page");
        native.settle_each_turn = true;
        native.settle_tab(cx, surface, id);
        assert_eq!(ask(cx, native, surface, id, "inner.scrollTop + ',' + scrollY"), "0,200", "the box went down and back, the root stayed");
        let c = surface.compositor();
        assert_eq!((c.committed.as_ref().unwrap().ack_wheel_seq, c.async_scroll_hits, c.fallback_scroll_hits), (2, 1, 2));
    });
}

/// Zoomed (150%, 200%) on a 2x display: a wheel in surface points over an inner scroller goes
/// to the page in its CSS px, one beside it scrolls the root by its CSS length, and a scroll
/// bar drag in surface points lands at the CSS scroll it shows, after which the box, scrolled
/// out of view, no longer takes the wheel.
#[test]
fn zoomed_wheels_scrollbar_drags_and_inner_scrollers_share_one_coordinate_space() {
    with_native(|cx, view| {
        let rows: String = (0..50).map(|i| format!("<div style='height:40px'>inner {i}</div>")).collect();
        let id = scroll_page(cx, view, &format!("<div id=inner style='height:200px;overflow:auto'>{rows}</div>"));
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.sync_viewport(cx, surface, dvec2(1280., 770.), 2.0);
        for z in [1.5f32, 2.0] {
            native.set_zoom(cx, surface, id, z);
            assert_eq!(ask(cx, native, surface, id, "(inner.scrollTop = 0, scrollTo(0, 0), scrollY)"), "0", "a fresh start at {z}");
            native.wheel_scroll(cx, surface, 100. * z, 100. * z, 0., 40. * z);
            assert_eq!(ask(cx, native, surface, id, "inner.scrollTop + ',' + scrollY"), "40,0", "the box took it at {z}");
            native.wheel_scroll(cx, surface, 100. * z, 300. * z, 0., 60. * z);
            let c = surface.compositor();
            assert_eq!((c.local_scroll.y, shown(surface)), (60., 60. * z), "the root moved 60 CSS px at {z}");
            native.wheel_scroll(cx, surface, 100. * z, 100. * z, 0., 40. * z);
            assert_eq!(ask(cx, native, surface, id, "inner.scrollTop + ',' + scrollY"), "80,60", "the box, 60 px up, still takes it at {z}");
            native.scroll_to(cx, surface, 0., 900.);
            native.settle_tab(cx, surface, id);
            assert_eq!((surface.compositor().local_scroll.y, shown(surface)), (900. / z, 900.), "the drag shows where it went at {z}");
            native.wheel_scroll(cx, surface, 100. * z, 100. * z, 0., 40. * z);
            assert_eq!((surface.compositor().local_scroll.y, shown(surface)), (900. / z + 40., 900. + 40. * z), "the root takes it at {z}");
            assert_eq!(ask(cx, native, surface, id, "inner.scrollTop + ',' + scrollY"), format!("80,{}", 900. / z + 40.));
        }
    });
}

/// A 300x250 map whose wheel listener is not passive takes only the wheels over it: the page's
/// passive window listener leaves the rest to the compositor, which scrolls the page by itself
/// beside and below the map, at 100% and zoomed alike (the rects are CSS px).
#[test]
fn localized_non_passive_map_widget_only_blocks_async_scroll_inside_map_rect() {
    with_native(|cx, view| {
        let id = scroll_page(cx, view, "<div id=map style='margin-left:50px;width:300px;height:250px;overflow:hidden'>map</div><script>
            document.getElementById('map').addEventListener('wheel', e => { e.preventDefault(); console.log('map ' + e.deltaY) }, { passive: false });
            addEventListener('wheel', e => e.preventDefault(), { passive: true });
            </script>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let rects = |s: &WebSurface| s.compositor().committed.as_ref().unwrap().non_passive_wheel_rects.clone();
        assert_eq!(rects(surface), vec![wt::Rect::new(50., 0., 300., 250.)], "the map's box, nothing else");
        native.wheel_scroll(cx, surface, 100., 100., 0., 40.);
        assert!(page_logged(native, id, "map 40"), "the map's listener got the wheel over it");
        assert_eq!((shown(surface), surface.compositor().local_scroll.y), (0., 0.), "and its preventDefault() kept the page still");
        native.wheel_scroll(cx, surface, 100., 400., 0., 40.);
        assert_eq!((shown(surface), surface.compositor().local_scroll.y), (40., 40.), "below the map the compositor scrolled");
        assert_eq!(rects(surface), vec![wt::Rect::new(50., 0., 300., 210.)], "the next frame moved the map up with the page");
        native.wheel_scroll(cx, surface, 400., 100., 0., 40.);
        assert_eq!(surface.compositor().local_scroll.y, 80., "beside the map too");
        let c = surface.compositor();
        assert_eq!((c.async_scroll_hits, c.fallback_scroll_hits), (2, 1), "only the wheel over the map went to the page");

        let z = 1.5;
        native.sync_viewport(cx, surface, dvec2(1280., 770.), 2.0);
        native.set_zoom(cx, surface, id, z);
        assert_eq!(ask(cx, native, surface, id, "(scrollTo(0, 0), scrollY)"), "0", "a fresh start at {z}");
        assert_eq!(rects(surface), vec![wt::Rect::new(50., 0., 300., 250.)], "the map's box in CSS px at {z}");
        native.wheel_scroll(cx, surface, 100. * z, 100. * z, 0., 30. * z);
        assert!(page_logged(native, id, "map 30"), "a wheel over the zoomed map is the map's");
        assert_eq!(surface.compositor().local_scroll.y, 0.);
        native.wheel_scroll(cx, surface, 400. * z, 100. * z, 0., 60. * z);
        assert_eq!((surface.compositor().local_scroll.y, shown(surface)), (60., 60. * z), "beside it the root moved 60 CSS px at {z}");
        let c = surface.compositor();
        assert_eq!((c.async_scroll_hits, c.fallback_scroll_hits), (3, 2), "the zoomed wheels split the same way");
    });
}

/// A favicon belongs to its origin: a navigation to another one drops it at once, before the
/// new page has an icon, whether a load starts it or the site reports the commit; one of the
/// same origin keeps it; the new origin's own icon survives the chrome snapshot of its commit.
#[test]
fn cross_origin_navigation_clears_stale_tab_favicon() {
    with_native(|cx, view| {
        let id = view.new_tab(cx, "about:blank", true);
        load(cx, view, id, "https://one.test/", "<title>one</title>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let icon = |native: &NativeBackend| SiteEvent::Runtime { tab_id: native.tabs[&id].wire_id,
            event: RuntimeEvent::FaviconChanged(Some(FaviconImage::Rgba { width: 1, height: 1, rgba: vec![200, 0, 0, 255] })) };
        let key = native.tabs[&id].site_key.clone();
        native.site_event(cx, surface, &key, icon(native));
        assert!(native.tabs[&id].favicon.is_some(), "one.test shows its icon");

        // The site's own reset of a new document's icon waits: only the browser's view counts here.
        native.settle_each_turn = false;
        load(cx, view, id, "https://one.test/next", "<title>next</title>");
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        assert!(native.tabs[&id].favicon.is_some(), "a page of the same origin keeps it");
        // The next page settles (its site idle before the tab leaves it) and gets its icon.
        native.settle_each_turn = true;
        native.settle_tab(cx, surface, id);
        native.site_event(cx, surface, &key, icon(native));
        native.settle_each_turn = false;
        load(cx, view, id, "https://two.test/", "<title>two</title>");
        assert!(view.native.as_ref().unwrap().tabs[&id].favicon.is_none(), "a load of another origin drops it at once");

        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.settle_each_turn = true;
        native.settle_tab(cx, surface, id);
        let (key, wire) = (native.tabs[&id].site_key.clone(), native.tabs[&id].wire_id);
        native.site_event(cx, surface, &key, icon(native));
        assert!(native.tabs[&id].favicon.is_some(), "two.test shows its own icon");
        let snapshot = |url: &str| SiteEvent::ChromeSnapshot { tab_id: wire, url: url.into(), title: "t".into(), loading: false,
            can_go_back: false, can_go_forward: false, stats: PageStats::default() };
        native.site_event(cx, surface, &key, snapshot("https://two.test/#more"));
        assert!(native.tabs[&id].favicon.is_some(), "a commit on the same origin keeps it");

        // A commit the site reports, in one batch: the URL, the new origin's icon, the snapshot.
        native.site_event(cx, surface, &key, SiteEvent::Page { tab_id: wire, event: wt::PageEvent::UrlChanged("https://three.test/".into()) });
        assert!(native.tabs[&id].favicon.is_none(), "a commit to another origin drops it before that page has an icon");
        native.site_event(cx, surface, &key, icon(native));
        native.site_event(cx, surface, &key, snapshot("https://three.test/"));
        assert!(native.tabs[&id].favicon.is_some(), "three.test's own icon outlives the snapshot of its commit");
        native.site_event(cx, surface, &key, snapshot("https://four.test/"));
        assert!(native.tabs[&id].favicon.is_none(), "a snapshot alone of another origin drops it too");

        native.site_event(cx, surface, &key, icon(native));
        native.settle_each_turn = false;
        native.open(cx, surface, id, "data:text/html,<title>data</title>", None);
        assert!(native.tabs[&id].favicon.is_none(), "opening an opaque page drops four.test's icon at once");
        native.settle_each_turn = true;
        native.settle_tab(cx, surface, id);
    });
}
