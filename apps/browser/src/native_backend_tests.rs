//! The native engine's news for the chrome.
#![forbid(unsafe_code)]

use super::*;
use crate::WebViewAction;
use makepad_web_runtime::{RuntimeEvent, SiteEvent};
use std::time::Instant;

#[test]
fn profile_startup_keeps_pending_tabs_and_attaches_the_saved_http_cache() {
    use makepad_web_net::{FetchRequest, MockTransport, NetLimits, RawHttpResponse, SharedFetchClient, Url};
    let profile = crate::persist::TestProfile::new("startup");
    let url = Url::parse("https://startup.example/asset").unwrap();
    let client = |transport, jar| SharedFetchClient::with_cookies_and_profile(
        transport, NetLimits::default(), jar, Default::default());
    {
        let _writer = profile.start();
        let network = ProfileNetwork::open(&profile.dir).unwrap();
        let mut transport = MockTransport::default();
        let mut response = RawHttpResponse::new(200, b"saved".to_vec());
        response.headers.push(("Cache-Control".into(), "public, max-age=3600".into()));
        transport.insert("GET", &url, response);
        client(transport, network.cookies.clone()).fetch(FetchRequest::get(url.clone())).unwrap();
    }

    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    app.open_profile(&mut cx, crate::EngineMode::Native, Some(profile.dir.clone()));
    let id = app.with_webview(&mut cx, |cx, view| {
        assert_eq!(view.opening, Some(crate::EngineMode::Native));
        assert!(view.native.is_none());
        let first = view.new_tab(cx, "about:blank", true);
        let id = view.new_tab(cx, "about:blank", true);
        view.close_tab(cx, first);
        view.navigate(cx, &url.as_str());
        view.media_command(cx, crate::media_ui::MediaUiCommand::ToggleMute);
        view.stop(cx);
        id
    }).unwrap();
    app.refresh_chrome(&mut cx);
    app.set_smooth_scroll(&mut cx, false);
    for window in cx.windows.id_iter().collect::<Vec<_>>() {
        let geom = &mut cx.windows[window].window_geom;
        geom.inner_size = dvec2(1280., 860.);
        geom.dpi_factor = 1.;
    }
    cx.redraw_all();
    let draw = Event::Draw(std::mem::take(&mut cx.new_draw_event));
    AppMain::handle_event(&mut app, &mut cx, &draw);
    assert!(app.ui.text_input(&cx, ids!(omnibox)).area().is_valid(&cx));
    app.with_webview(&mut cx, |cx, view| {
        assert!(view.native_surface.area().is_valid(cx));
        assert!(view.native.is_none() && view.active_info().media.unwrap().audio.muted);
    }).unwrap();
    attach_opened(&mut cx, &mut app);
    app.with_webview(&mut cx, |cx, view| {
        assert!(!view.smooth_scroll());
        let native = view.native.as_ref().unwrap();
        assert_eq!(native.tabs.len(), 1);
        assert!(native.tabs[&id].muted);
        assert_eq!(native.tabs[&id].url(), url.as_str());
        assert_eq!(native.tabs[&id].wire_id, 0, "Stop prevented the pending navigation");
        let offline = client(MockTransport::default(), native.cookies.clone());
        assert_eq!(offline.fetch(FetchRequest::get(url)).unwrap().body, b"saved");
        assert_eq!(offline.cache_stats().hits, 1);
        view.shutdown_all(cx);
    }).unwrap();
}

/// Attaches the profile being opened. The wait is the pool's, away from the UI handler, without racing a sleep.
fn attach_opened(cx: &mut Cx, app: &mut crate::App) {
    let task = app.opening.take().unwrap();
    let (done, ready) = std::sync::mpsc::sync_channel(1);
    cx.task_pool().submit(makepad_platform::thread::Class::Background, move || {
        let _ = done.try_send(task.join());
    }).unwrap().detach();
    let opened = ready.recv_timeout(Duration::from_secs(3)).unwrap().unwrap();
    app.attach_profile(cx, opened);
}

#[test]
fn the_start_page_runs_before_the_profile_and_every_other_page_waits_for_it() {
    let profile = crate::persist::TestProfile::new("start-page");
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    app.open_profile(&mut cx, crate::EngineMode::Native, Some(profile.dir.clone()));
    let start = crate::theme::native_welcome_url(&crate::palette());
    let [first, held, stopped, closed] = app.with_webview(&mut cx, |cx, view| {
        view.start_before_profile(cx);
        let first = view.new_tab(cx, &start, true);
        let native = view.native.as_mut().unwrap();
        assert!(native.awaits_profile());
        native.sync_viewport(cx, &mut view.native_surface, dvec2(900., 600.), 1.);
        assert_ne!(native.tabs[&first].wire_id, 0, "the start page has its site");
        wait_for(cx, native, &mut view.native_surface, "the start page", |n| !n.tabs[&first].loading());

        let held = view.new_tab(cx, "data:text/html,<title>Held</title>", false);
        let closed = view.new_tab(cx, "https://closed.example/", false);
        view.close_tab(cx, closed);
        let stopped = view.new_tab(cx, "https://stopped.example/", true);
        view.stop(cx);
        view.activate(cx, first);
        let native = view.native.as_ref().unwrap();
        for id in [held, stopped] { assert_eq!(native.tabs[&id].wire_id, 0, "no page but the start page has a site yet"); }
        assert!(native.tabs[&held].loading());
        [first, held, stopped, closed]
    }).unwrap();
    attach_opened(&mut cx, &mut app);
    app.with_webview(&mut cx, |cx, view| {
        let native = view.native.as_mut().unwrap();
        assert!(!native.awaits_profile());
        assert_ne!(native.tabs[&held].wire_id, 0, "the held page opened with the profile");
        wait_for(cx, native, &mut view.native_surface, "the held page", |n| !n.tabs[&held].loading());
        assert_eq!(native.tabs[&stopped].wire_id, 0, "Stop let go of its page");
        assert!(!native.tabs.contains_key(&closed));
        assert_eq!(native.tabs[&first].url(), start, "the start page went on");
        view.shutdown_all(cx);
    }).unwrap();
}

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
        view.native = Some(NativeBackend::new(view.widget_uid(), false, Default::default()));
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
        assert!(native.has_pending_raf(surface), "the shown page asks for a display frame");
        native.show(cx, surface, Some(foreground));
        assert!(!native.has_pending_raf(surface), "hidden animation must not request display frames");
        assert!(!native.tabs[&animating].needs_raf, "the hidden page's site withdrew its request");
        let logged = |native: &NativeBackend, message: &str| native.tabs[&animating].log.iter()
            .any(|entry| entry.from_page && entry.text.as_ref() == message);

        native.eval_js(cx, surface, foreground, "sender.postMessage('hidden message')".into());
        wait_for(cx, native, surface, "the hidden page's message", |n| logged(n, "hidden message"));
        native.render_frame(cx, surface, 1);
        native.settle_tab(cx, surface, animating);
        assert!(!logged(native, "animation frame"), "hidden turns never run rAF");

        native.show(cx, surface, Some(animating));
        assert!(native.has_pending_raf(surface), "show restores the queued animation");
        native.render_frame(cx, surface, 2);
        assert!(logged(native, "animation frame"), "the first foreground frame runs the callback");
        assert!(!native.has_pending_raf(surface), "the callback ran; no further frame is asked for");
    }).unwrap();
}

#[test]
fn a_new_time_zone_reaches_the_site_that_runs_and_the_next_one() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    app.with_webview(&mut cx, |cx, view| {
        view.native = Some(NativeBackend::new(view.widget_uid(), false, Default::default()));
        let first = view.new_tab(cx, "about:blank", true);
        let second = view.new_tab(cx, "about:blank", false);
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        let load = |base: &str| wt::PageCommand::LoadHtml { base_url: base.into(),
            html: "<script>const zone = () => console.log(Intl.DateTimeFormat().resolvedOptions().timeZone); zone()</script>".into() };
        let logged = |native: &NativeBackend, id: TabId, zone: &str| native.tabs[&id].log.iter().any(|e| e.text.as_ref() == zone);
        native.set_timezone(Some("Europe/Amsterdam".into()));
        native.command(cx, surface, first, load("https://one.test/"));
        wait_for(cx, native, surface, "the first zone", |n| logged(n, first, "Europe/Amsterdam"));

        native.set_timezone(Some("Asia/Tokyo".into()));
        native.eval_js(cx, surface, first, "zone()".into());
        wait_for(cx, native, surface, "the new zone in a loaded page", |n| logged(n, first, "Asia/Tokyo"));
        native.command(cx, surface, second, load("https://two.test/"));
        wait_for(cx, native, surface, "the new zone in a new site", |n| logged(n, second, "Asia/Tokyo"));
    }).unwrap();
}

#[test]
fn hover_url_change_sets_hover_changed_not_tabs_changed() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    app.with_webview(&mut cx, |cx, view| {
        view.native = Some(NativeBackend::new(view.widget_uid(), false, Default::default()));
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

#[test]
fn origin_private_files_survive_a_restart_and_stay_out_of_other_profiles() {
    use crate::persist::{ProfileWriter, TestProfile};
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    let on_disk = TestProfile::new("opfs");
    let dir = &on_disk.dir;
    app.with_webview(&mut cx, |cx, view| {
        // Says what the last visit left in the file, then writes it.
        let mut visit = |cx: &mut Cx, dir: Option<PathBuf>, expected: &str| {
            let profile = Arc::new(ProfileWriter::start(&cx.thread_spawner(), dir));
            view.native = Some(NativeBackend::new(view.widget_uid(), false, profile));
            let id = view.new_tab(cx, "about:blank", true);
            let native = view.native.as_mut().unwrap();
            native.command(cx, &mut view.native_surface, id, wt::PageCommand::LoadHtml {
                base_url: "https://files.test/".into(),
                html: "<script>(async () => {
                    const dir = await navigator.storage.getDirectory();
                    const old = await dir.getFileHandle('note').then(h => h.getFile()).then(f => f.text(), () => 'nothing');
                    const out = await (await dir.getFileHandle('note', {create: true})).createWritable();
                    await out.write('a note'); await out.close();
                    console.log('found ' + old);
                })()</script>".into(),
            });
            wait_for(cx, native, &mut view.native_surface, expected, |n| n.tabs[&id].log.iter().any(|e| e.text.as_ref() == expected));
            view.shutdown_all(cx);
        };
        visit(cx, Some(dir.clone()), "found nothing");
        visit(cx, Some(dir.clone()), "found a note");
        // A profile without a folder is the private one: it neither reads the files nor leaves any.
        visit(cx, None, "found nothing");
        visit(cx, None, "found nothing");
    }).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let files = std::fs::read_dir(dir.join("o")).unwrap().flatten().map(|e| e.path().join("opfs"))
            .find(|path| path.is_dir()).expect("versioned OPFS directory");
        assert_eq!(std::fs::metadata(files).unwrap().permissions().mode() & 0o777, 0o700, "only this user reads them");
    }
}

/// Hands the tab's site news to the backend as its thread would.
fn deliver(cx: &mut Cx, native: &mut NativeBackend, surface: &mut WebSurface, id: TabId, event: impl FnOnce(u64) -> SiteEvent) {
    let (key, wire) = (native.tabs[&id].site_key.clone(), native.tabs[&id].wire_id);
    native.site_event(cx, surface, &key, event(wire));
}

#[test]
fn media_permission_answers_the_requesting_frame_only_on_its_original_wire() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    app.with_webview(&mut cx, |cx, view| {
        view.native = Some(NativeBackend::new(view.widget_uid(), false, Default::default()));
        let id = view.new_tab(cx, "about:blank", true);
        let native = view.native.as_mut().unwrap();
        let surface = &mut view.native_surface;
        native.command(cx, surface, id, wt::PageCommand::LoadHtml {
            base_url: "https://top.test/".into(), html: "<title>Top</title>".into(),
        });
        let wire = native.tabs[&id].wire_id;
        assert_ne!(wire, 0);
        // Keep outgoing commands in the placement's normal retry queue.
        let viewport = native.viewport.take();
        for request_id in [11, 12] {
            let event = RuntimeEvent::MediaPermissionPrompt {
                request_id, origin: "https://frame.test".into(), audio: true, video: false,
            };
            deliver(cx, native, surface, id, |tab_id| SiteEvent::Runtime { tab_id, event });
            if request_id == 12 { native.tabs.get_mut(&id).unwrap().prompt_wire = wire + 1; }
            native.respond_media_permission(cx, surface, id, PromptChoice::AllowOnce);
        }
        let replies: Vec<_> = native.tabs[&id].retry.iter().filter_map(|cmd| match cmd {
            SiteCommand::Page { tab_id, cmd: wt::PageCommand::MediaPermissionDecision { request_id, .. } } => Some((*tab_id, *request_id)),
            _ => None,
        }).collect();
        assert_eq!(replies, [(wire, 11)]);
        native.viewport = viewport;
    }).unwrap();
}

#[test]
fn active_page_stats_refresh_the_status_bar_with_devtools_closed() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    assert!(!app.devtools_open);
    let (actions, stats) = app.with_webview(&mut cx, |cx, view| {
        view.native = Some(NativeBackend::new(view.widget_uid(), false, Default::default()));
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
