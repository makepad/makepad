//! The native engine's news for the chrome.
#![forbid(unsafe_code)]

use super::*;
use crate::WebViewAction;
use makepad_web_runtime::{RuntimeEvent, SiteEvent};
use std::time::Instant;

/// Takes the sites' news until `done` holds; a site that never delivers fails the test.
pub(super) fn wait_for(cx: &mut Cx, native: &mut NativeBackend, surface: &mut WebSurface, what: &str,
    done: impl Fn(&NativeBackend) -> bool) {
    let start = Instant::now();
    loop {
        native.drain_events(cx, surface);
        if done(native) { return; }
        assert!(start.elapsed() < Duration::from_secs(5), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn hidden_tabs_get_no_animation_frames_but_still_receive_messages() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    app.with_webview(&mut cx, |cx, view| {
        view.native = Some(NativeBackend::new_with_profile_dir(view.widget_uid(), false, None));
        let animating = view.new_tab(cx, "about:blank", true);
        let foreground = view.new_tab(cx, "about:blank", false);
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.command(cx, surface, animating, wt::PageCommand::LoadHtml {
            base_url: "https://animation.test/".into(),
            html: "<script>
                const receiver = new BroadcastChannel('background');
                receiver.onmessage = event => console.log(event.data);
                requestAnimationFrame(() => console.log('animation frame'));
            </script>".into(),
        });
        native.command(cx, surface, foreground, wt::PageCommand::LoadHtml {
            base_url: "https://animation.test/other".into(),
            html: "<script>const sender = new BroadcastChannel('background')</script>".into(),
        });
        assert_eq!(native.tabs[&animating].site_key, native.tabs[&foreground].site_key, "one site, one thread");
        assert!(native.has_pending_raf(), "the shown page asks for a display frame");
        native.show(cx, surface, Some(foreground));
        assert!(!native.has_pending_raf(), "hidden animation must not request display frames");
        assert!(!native.tabs[&animating].needs_raf, "the hidden page's site withdrew its request");
        let logged = |native: &NativeBackend, message: &str| native.tabs[&animating].log.iter()
            .any(|entry| entry.from_page && entry.text.as_ref() == message);

        native.eval_js(cx, surface, foreground, "sender.postMessage('hidden message')".into());
        wait_for(cx, native, surface, "the hidden page's message", |n| logged(n, "hidden message"));
        native.render_frame(cx, surface, 1);
        native.settle_tab(cx, surface, animating);
        assert!(!logged(native, "animation frame"), "hidden turns never run rAF");

        native.show(cx, surface, Some(animating));
        assert!(native.has_pending_raf(), "show restores the queued animation");
        native.render_frame(cx, surface, 2);
        assert!(logged(native, "animation frame"), "the first foreground frame runs the callback");
        assert!(!native.has_pending_raf(), "the callback ran; no further frame is asked for");
    }).unwrap();
}

#[test]
fn hover_url_change_sets_hover_changed_not_tabs_changed() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    app.with_webview(&mut cx, |cx, view| {
        view.native = Some(NativeBackend::new_with_profile_dir(view.widget_uid(), false, None));
        let id = view.new_tab(cx, "about:blank", true);
        let native = view.native.as_mut().unwrap();
        native.command(cx, &mut view.native_surface, id, wt::PageCommand::LoadHtml {
            base_url: "https://example.org/".into(),
            html: "<body style=\"margin:0\"><a href=\"https://example.invalid/x\" style=\"display:block;width:200px;height:40px\">Go</a></body>".into(),
        });
        native.settle_idle(cx, &mut view.native_surface, id, Duration::from_secs(2));
        native.take_changed();
        assert!(!native.has_changes() && !native.has_hover_change(), "nothing new after the load is taken");

        native.input(cx, &mut view.native_surface, wt::WebInputEvent::MouseMove { x: 20.0, y: 20.0 });
        assert_eq!(native.active_hovered_url(), Some("https://example.invalid/x"));
        assert!(native.has_hover_change(), "the hover pill has news");
        assert!(!native.has_changes(), "the tabs do not: no full chrome refresh");
        assert!(native.take_hover_change() && !native.take_hover_change(), "taken once");

        native.input(cx, &mut view.native_surface, wt::WebInputEvent::MouseMove { x: 300.0, y: 300.0 });
        assert_eq!(native.active_hovered_url(), None);
        assert!(native.has_hover_change() && !native.has_changes(), "leaving the link is hover news too");
        native.mark_changed();
        assert!(native.take_changed(), "a full refresh shows the hover as well");
        assert!(!native.has_hover_change(), "so it takes the hover news with it");
    }).unwrap();
}

/// Hands the tab's site news to the backend as its thread would.
fn deliver(cx: &mut Cx, native: &mut NativeBackend, surface: &mut WebSurface, id: TabId, event: impl FnOnce(u64) -> SiteEvent) {
    let (key, wire) = (native.tabs[&id].site_key.clone(), native.tabs[&id].wire_id);
    native.site_event(cx, surface, &key, event(wire));
}

#[test]
fn active_page_stats_refresh_the_status_bar_with_devtools_closed() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    assert!(!app.devtools_open);
    let (actions, stats) = app.with_webview(&mut cx, |cx, view| {
        view.native = Some(NativeBackend::new_with_profile_dir(view.widget_uid(), false, None));
        let id = view.new_tab(cx, "about:blank", true);
        let other = view.new_tab(cx, "about:blank", false);
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.settle_idle(cx, surface, id, Duration::from_secs(2));
        native.settle_idle(cx, surface, other, Duration::from_secs(2));
        native.take_changed();
        let runtime = |event: RuntimeEvent| move |tab_id| SiteEvent::Runtime { tab_id, event };
        let mut other_stats = native.tabs[&other].stats;
        other_stats.dom_nodes += 1;
        deliver(cx, native, surface, other, runtime(RuntimeEvent::StatsUpdated(other_stats)));
        assert!(!native.has_changes() && !native.take_status_changed(), "background stats reached chrome");

        let stats = native.tabs[&id].stats;
        deliver(cx, native, surface, id, runtime(RuntimeEvent::StatsUpdated(stats)));
        assert!(!native.has_changes() && !native.take_status_changed(), "unchanged stats skip redundant status refresh");

        let mut updated = stats;
        updated.dom_nodes += 1;
        deliver(cx, native, surface, id, runtime(RuntimeEvent::StatsUpdated(updated)));
        assert!(!native.has_changes() && native.take_status_changed(), "active stats need only the status bar");
        assert!(!native.take_status_changed(), "each update is taken once");

        deliver(cx, native, surface, id, runtime(RuntimeEvent::StatsUpdated(stats)));
        deliver(cx, native, surface, id, |tab_id| SiteEvent::Page { tab_id, event: wt::PageEvent::TitleChanged("new title".into()) });
        assert!(native.take_changed(), "a title change needs full chrome");
        assert!(!native.take_status_changed(), "full chrome already includes status");

        // A paint can change the number of items; the site's chrome snapshot carries it.
        let chrome = native.tabs[&id].chrome.clone();
        let mut painted = stats;
        painted.display_items += 1;
        deliver(cx, native, surface, id, |tab_id| SiteEvent::ChromeSnapshot { tab_id, url: chrome.url, title: chrome.title,
            loading: chrome.loading, can_go_back: chrome.can_go_back, can_go_forward: chrome.can_go_forward, stats: painted });
        assert!(native.has_status_change() && !native.has_changes(), "paint counters need only the status bar");
        (cx.capture_actions(|cx| view.after_native(cx)), painted)
    }).unwrap();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].as_widget_action().unwrap().cast::<WebViewAction>(), WebViewAction::StatusChanged);
    app.handle_actions(&mut cx, &actions);
    let text = app.ui.label(&cx, ids!(status_right)).text();
    assert!(text.contains(&format!("{} DOM · {} boxes · {} items", stats.dom_nodes, stats.layout_boxes, stats.display_items)),
        "status bar after a paint: {text}");
}
