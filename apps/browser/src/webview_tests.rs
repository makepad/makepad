#![forbid(unsafe_code)]
//! The page area's tests: window.open routing, an OAuth popup's navigation, form POST and
//! self-close, the omnibox submit and link click chrome, a new tab's omnibox focus, the narrow
//! window's reload / stop, page zoom, Stop & Revoke, and the runtime's audio signals.

use super::*;
use makepad_widgets::event::{DigitId, TouchPoint, TouchState, TouchUpdateEvent};

#[test]
fn video_only_wakes_skip_the_tick_before_the_picture_is_due() {
    let now = Instant::now();
    for hz in [60., 120.] {
        let tick = Duration::from_secs_f64(1. / hz);
        for at in [now - tick, now, now + tick / 2, now + tick, now + tick + tick / 2, now + tick * 2] {
            assert_eq!(WebView::video_wake(now, at, tick, None), None);
        }
        for delay in [tick * 2 + Duration::from_nanos(1), tick * 2 + tick / 4, tick * 2 + tick / 2, tick * 3, tick * 4, tick * 8] {
            let due = now + delay;
            let wake = WebView::video_wake(now, due, tick, None).unwrap();
            assert_eq!(wake, due - tick);
            assert!(wake > now + tick && wake < due);
            assert_eq!(WebView::video_wake(wake, due, tick, None), None);
        }
    }
}

#[test]
fn video_timer_survives_signals_and_tracks_earlier_pictures() {
    let now = Instant::now();
    for hz in [60., 120.] {
        let tick = Duration::from_secs_f64(1. / hz);
        let due = now + tick * 3;
        let wake = WebView::video_wake(now, due, tick, None).unwrap();
        let armed = Some(wake);
        for elapsed in [tick / 2, tick, tick + tick / 4] {
            assert_eq!(WebView::video_wake(now + elapsed, due, tick, armed), armed);
        }
        assert_eq!(WebView::video_wake(now + tick, due + tick, tick, armed), armed);
        assert_eq!(WebView::video_wake(now + tick, due - tick / 4, tick, armed), Some(wake - tick / 4));
        assert_eq!(WebView::video_wake(now + tick, due - tick, tick, armed), None);
        assert_eq!(WebView::video_wake(wake, due, tick, armed), None);
        assert_eq!(WebView::video_wake(now, due, tick, Some(now)), Some(wake));
    }
}

#[test]
fn animation_and_wheel_input_preempt_a_video_timer() {
    use wt::media::{AudioClockSnapshot, VideoFrameStamp, VideoFrameSurface, VideoPresentedMeta, VideoSurfaceSource};
    struct PictureAt(u64);
    impl VideoSurfaceSource for PictureAt {
        fn take_due(&mut self, _: u64, _: Option<AudioClockSnapshot>) -> Option<(VideoFrameStamp, Arc<VideoFrameSurface>)> { None }
        fn presented(&mut self, _: VideoPresentedMeta) {}
        fn next_due_ns(&mut self, _: u64, _: Option<AudioClockSnapshot>) -> Option<u64> { Some(self.0) }
    }

    let (mut cx, app) = app_with_page("https://video.test/", "<body>ready</body>");
    app.with_webview(&mut cx, |cx, view| {
        let id = view.active_id().unwrap();
        let picture = PictureAt(wt::media::host_now_ns() + 1_000_000_000);
        view.native.as_mut().unwrap().tabs.get_mut(&id).unwrap().video_sources.insert(wt::VideoHandle(1), Box::new(picture));
        for animation in [true, false] {
            view.native_frame = NextFrame::default();
            view.native.as_mut().unwrap().tabs.get_mut(&id).unwrap().needs_raf = false;
            view.schedule_native_wakeup(cx);
            assert!(view.video_timer.is_some());
            assert!(!cx.next_frame_is_pending(view.native_frame));
            if animation {
                view.native.as_mut().unwrap().tabs.get_mut(&id).unwrap().needs_raf = true;
            } else {
                view.wheel_coalescer.push(10., 10., 0., 40., makepad_web_renderer::SurfaceScrollPhase::None, true);
            }
            view.schedule_native_wakeup(cx);
            assert!(view.video_timer.is_none());
            assert!(cx.next_frame_is_pending(view.native_frame));
        }
    }).unwrap();
}

#[test]
fn window_open_routes_actions_to_the_originating_tab() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    let (opener, active) = app.with_webview(&mut cx, |cx, view| {
        view.native = Some(NativeBackend::new(view.uid, false, Default::default()));
        let opener = view.new_tab(cx, "about:blank", true);
        view.native.as_mut().unwrap().command(cx, &mut view.native_surface, opener, wt::PageCommand::LoadHtml {
            base_url: "https://example.org/page".into(), html: "<title>Opener</title>".into(),
        });
        let active = view.new_tab(cx, "about:blank", true);
        (opener, active)
    }).unwrap();
    let actions = cx.capture_actions(|cx| {
        app.with_webview(cx, |cx, view| {
            view.native.as_mut().unwrap().eval_js(cx, &mut view.native_surface, opener,
                "window.open('data:text/html,popup', '_blank'); window.open('data:text/html,replaced', '_self')".into());
        });
    });
    app.handle_actions(&mut cx, &actions);
    app.with_webview(&mut cx, |_, view| {
        assert_eq!(view.active_id(), Some(active), "a background opener keeps the foreground tab selected");
        assert_eq!(view.active_info().url, "about:blank");
        assert_eq!(view.tab_count(), 3);
        let source = &view.tabs.tabs[view.tabs.index_of(opener).unwrap()];
        assert_eq!(source.url, "data:text/html,replaced");
        assert!(view.tabs.tabs.iter().any(|tab| tab.url == "data:text/html,popup" && tab.id != opener));
    }).unwrap();

    let actions = cx.capture_actions(|cx| {
        app.with_webview(cx, |cx, view| {
            view.native.as_mut().unwrap().command(cx, &mut view.native_surface, active, wt::PageCommand::LoadHtml {
                base_url: "https://example.org/active".into(),
                html: "<body style='margin:0'><p>Active page</p>
                    <script>document.addEventListener('mousemove', () => console.log('before self navigation'))</script>".into(),
            });
            view.eval_js(cx, "window.open('data:text/html,active-replaced', '_self')".into());
            pointer_sample(view, cx, 13., 13.);
        });
    });
    app.handle_actions(&mut cx, &actions);
    app.with_webview(&mut cx, |_, view| {
        assert_eq!(view.active_id(), Some(active));
        assert_eq!(view.active_info().url, "data:text/html,active-replaced");
        assert!(!view.wheel_coalescer.has_held_pointer());
        assert!(view.console().unwrap().2.iter().any(|e| e.from_page && e.text.as_ref() == "before self navigation"),
            "open_from_page delivered the move to the outgoing active document");
    }).unwrap();
}

#[test]
fn oauth_popup_is_navigated_posted_to_and_closes_itself() {
    use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse};
    // Every request of the test's pages, answered in process.
    static SEEN: std::sync::Mutex<Vec<RawHttpRequest>> = std::sync::Mutex::new(Vec::new());
    struct Idp;
    impl NetTransport for Idp {
        fn round_trip(&self, req: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
            SEEN.lock().unwrap().push(req.clone());
            let origin = req.url.origin().to_string();
            let page = match (req.method.as_str(), origin.as_str(), req.url.path()) {
                ("GET", "https://idp.test", "/start" | "/consent") | ("GET", "https://sso.test", "/finish") => "<title>IdP</title>",
                ("POST", "https://idp.test", "/acs") => "<script>opener.postMessage('signed-in', 'https://rp.test'); window.close()</script>",
                _ => return Ok(RawHttpResponse::new(404, "")),
            };
            let mut response = RawHttpResponse::new(200, page);
            response.headers.push(("Content-Type".into(), "text/html".into()));
            Ok(response)
        }
    }
    /// Waits for the page the tab's navigation ends on. A page may idle only because its response
    /// goes on in another site's thread, which then loads it anew.
    fn settle_navigation(cx: &mut Cx, view: &mut WebView, tab: TabId) {
        let native = view.native.as_mut().unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let wire = native.tabs[&tab].wire_id;
            native.settle_idle(cx, &mut view.native_surface, tab, Duration::from_secs(5));
            let page = &native.tabs[&tab];
            if page.wire_id == wire && !page.loading() { return; }
            assert!(Instant::now() < deadline, "{} is still loading", page.url());
        }
    }
    /// Runs `source` in the page the tab is on or on its way to, until that is idle, then acts on
    /// what pages asked of the browser. A script sent any earlier would run in the page being left.
    fn run(cx: &mut Cx, app: &mut crate::App, tab: TabId, source: &str) {
        let actions = cx.capture_actions(|cx| {
            app.with_webview(cx, |cx, view| {
                settle_navigation(cx, view, tab);
                if source.is_empty() { return; }
                view.native.as_mut().unwrap().eval_js(cx, &mut view.native_surface, tab, source.into());
                settle_navigation(cx, view, tab);
            });
        });
        app.handle_actions(cx, &actions);
    }
    fn logged(cx: &mut Cx, app: &mut crate::App, tab: TabId, line: &str) -> bool {
        app.with_webview(cx, |_, view| view.native.as_ref().unwrap().console(tab)
            .is_some_and(|(_, log)| log.iter().any(|e| e.from_page && e.text.as_ref() == line))).unwrap()
    }
    fn newest_tab(cx: &mut Cx, app: &mut crate::App, known: &[TabId]) -> TabId {
        app.with_webview(cx, |_, view| view.tabs.tabs.iter().map(|t| t.id).find(|id| !known.contains(id)).unwrap()).unwrap()
    }

    let (mut cx, mut app) = app_with_page_after("https://rp.test/",
        r#"<form id=sso method=post action="https://idp.test/acs" target=oauth><input type=hidden name=SAMLResponse value="a b&c"></form>
        <script>onmessage = e => console.log('message:' + e.data + ':' + e.origin)</script>"#,
        |native| native.create_session = |size, config| makepad_web_runtime::PageSession::with_transport(size, config, Idp));
    let opener = app.with_webview(&mut cx, |_, view| view.active_id().unwrap()).unwrap();
    run(&mut cx, &mut app, opener, "var w = window.open('https://idp.test/start', 'oauth')");
    let popup = newest_tab(&mut cx, &mut app, &[opener]);
    run(&mut cx, &mut app, popup, "");

    // Another origin sends the popup on and replaces its entry, on another site too, but cannot
    // read where it is.
    run(&mut cx, &mut app, opener, "w.location = 'https://idp.test/consent'");
    run(&mut cx, &mut app, popup, "");
    run(&mut cx, &mut app, opener, "w.location.replace('https://sso.test/finish')");
    run(&mut cx, &mut app, popup, "console.log('popup:' + location.href + ':' + history.length + ':' + name)");
    assert!(logged(&mut cx, &mut app, popup, "popup:https://sso.test/finish:2:oauth"));
    run(&mut cx, &mut app, opener, "try { console.log(w.location.href) } catch (e) { console.log('read:' + e.name) }");
    assert!(logged(&mut cx, &mut app, opener, "read:SecurityError"));

    // A form POSTs into the named popup, whose page reports back and closes its own tab.
    run(&mut cx, &mut app, opener, "document.getElementById('sso').submit()");
    run(&mut cx, &mut app, popup, "");
    run(&mut cx, &mut app, opener, "console.log('closed:' + w.closed)");
    assert!(logged(&mut cx, &mut app, opener, "message:signed-in:https://idp.test"));
    assert!(logged(&mut cx, &mut app, opener, "closed:true"));
    let requests = std::mem::take(&mut *SEEN.lock().unwrap());
    let header = |r: &RawHttpRequest, name: &str| r.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.to_string());
    let documents: Vec<_> = requests.iter().filter(|r| r.url.path() != "/favicon.ico")
        .map(|r| (r.method.as_str(), r.url.to_string(), header(r, "Referer"))).collect();
    let referer = || Some("https://rp.test/".to_string());
    assert_eq!(documents, [("GET", "https://idp.test/start".into(), referer()), ("GET", "https://idp.test/consent".into(), referer()),
        ("GET", "https://sso.test/finish".into(), referer()), ("POST", "https://idp.test/acs".into(), referer())]);
    let acs = requests.iter().find(|r| r.method == "POST").unwrap();
    assert_eq!((header(acs, "Content-Type").as_deref(), header(acs, "Origin").as_deref()),
        (Some("application/x-www-form-urlencoded"), Some("https://rp.test")));
    assert_eq!(acs.body, b"SAMLResponse=a+b%26c");

    // A tab the user opened stays when its page calls `window.close()`.
    let user = app.with_webview(&mut cx, |cx, view| {
        assert_eq!(view.tab_count(), 1, "the popup closed itself");
        assert_eq!(view.active_id(), Some(opener), "closing the popup returns to its opener");
        let user = view.new_tab(cx, "about:blank", true);
        view.native.as_mut().unwrap().command(cx, &mut view.native_surface, user, wt::PageCommand::LoadHtml {
            base_url: "https://user.test/".into(), html: "<title>Typed</title>".into(),
        });
        user
    }).unwrap();
    run(&mut cx, &mut app, user, "window.close()");
    app.with_webview(&mut cx, |_, view| assert_eq!(view.tab_count(), 2, "only a tab a page opened closes itself")).unwrap();

    // A popup may send its opener elsewhere; the opener does not become a popup by it.
    run(&mut cx, &mut app, user, "window.open('https://idp.test/start', 'second')");
    let second = newest_tab(&mut cx, &mut app, &[opener, user]);
    run(&mut cx, &mut app, second, "opener.location = 'https://idp.test/consent'");
    run(&mut cx, &mut app, user, "console.log('user:' + location.href + ':' + (opener === null))");
    assert!(logged(&mut cx, &mut app, user, "user:https://idp.test/consent:true"));
}

#[test]
fn omnibox_submit_updates_chrome_and_stop_toggle_immediately() {
    use crate::chrome::TabStrip;
    use crate::loading::{LoadingBar, LoadingBarPhase};

    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    app.with_webview(&mut cx, |cx, view| {
        view.native = Some(NativeBackend::new(view.uid, false, Default::default()));
        let id = view.new_tab(cx, "about:blank", true);
        view.native.as_mut().unwrap().command(
            cx,
            &mut view.native_surface,
            id,
            wt::PageCommand::LoadHtml {
                base_url: "https://example.org/start".into(),
                html: "<title>Start</title><p>Ready</p>".into(),
            },
        );
        view.after_native(cx);
        // Observe the actual submit turn, before a site reply can be drained.
        // A test-only settle here could already deliver a failed DNS lookup.
        let native = view.native.as_mut().unwrap();
        native.settle_each_turn = false;
        native.create_session = |size, config| makepad_web_runtime::PageSession::with_transport(
            size, config, makepad_web_net::MockTransport::default());
    })
    .unwrap();
    app.refresh_chrome(&mut cx);

    assert!(app.ui.widget(&cx, ids!(reload_btn)).visible());
    assert!(!app.ui.widget(&cx, ids!(stop_btn)).visible());
    assert_eq!(
        app.ui.widget(&cx, ids!(loading_bar)).borrow::<LoadingBar>().unwrap().phase(),
        LoadingBarPhase::Idle
    );
    assert!(!app.ui.widget(&cx, ids!(tab_strip)).borrow::<TabStrip>().unwrap().any_loading());
    app.toggle_bookmark(&mut cx);
    assert!(app.ui.widget(&cx, ids!(star_on_btn)).visible(), "the star fills for the bookmarked start page");

    // Simulate pressing Enter in the focused omnibox.
    app.omnibox_focused = true;
    app.focus_omnibox_pending = true;
    app.navigate_from_omnibox(&mut cx, "example.invalid/next");

    // All visual loading cues must activate on this exact event turn.
    assert!(!app.omnibox_focused, "omnibox focus clears immediately on submit");
    assert!(!app.focus_omnibox_pending);
    assert_eq!(app.shown_url, "https://example.invalid/next");
    assert_eq!(app.ui.text_input(&cx, ids!(omnibox)).text(), "https://example.invalid/next");
    assert!(!app.ui.widget(&cx, ids!(star_on_btn)).visible() && app.ui.widget(&cx, ids!(star_btn)).visible(),
        "the star follows the submitted URL, which is not bookmarked");
    let info = app.with_webview(&mut cx, |_, view| view.active_info()).unwrap();
    assert!(info.loading, "tab enters loading immediately");
    assert!(!app.ui.widget(&cx, ids!(reload_btn)).visible(), "reload icon hides while loading");
    assert!(app.ui.widget(&cx, ids!(stop_btn)).visible(), "stop icon shows while loading");
    let bar_phase = app.ui.widget(&cx, ids!(loading_bar)).borrow::<LoadingBar>().unwrap().phase();
    assert_eq!(bar_phase, LoadingBarPhase::Loading);
    assert!(app.ui.widget(&cx, ids!(tab_strip)).borrow::<TabStrip>().unwrap().any_loading());
    assert_eq!(
        app.ui.label(&cx, ids!(status_left)).text(),
        "Loading https://example.invalid/next"
    );

    // Stopping cancels the load and restores reload immediately.
    app.with_webview(&mut cx, |cx, view| view.stop(cx));
    app.ui.widget(&cx, ids!(loading_bar)).borrow_mut::<LoadingBar>().unwrap().cancel(&mut cx);
    app.refresh_chrome(&mut cx);
    assert!(!app.with_webview(&mut cx, |_, view| view.active_info().loading).unwrap());
    assert!(app.ui.widget(&cx, ids!(reload_btn)).visible());
    assert!(!app.ui.widget(&cx, ids!(stop_btn)).visible());
    assert!(!app.ui.widget(&cx, ids!(tab_strip)).borrow::<TabStrip>().unwrap().any_loading());
    assert_eq!(
        app.ui.widget(&cx, ids!(loading_bar)).borrow::<LoadingBar>().unwrap().phase(),
        LoadingBarPhase::Fading
    );
}

#[test]
fn link_click_clears_hover_and_starts_loading_chrome_immediately() {
    use crate::chrome::TabStrip;
    use crate::loading::{LoadingBar, LoadingBarPhase};

    use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse};

    // Keep the destination pending through the click turn. A real DNS failure
    // can otherwise finish before the site reports its loading state.
    static REPLY: std::sync::Mutex<()> = std::sync::Mutex::new(());
    struct Destination;
    impl NetTransport for Destination {
        fn round_trip(&self, _: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
            let _reply = REPLY.lock().unwrap();
            Ok(RawHttpResponse::new(200, "<title>Destination</title>"))
        }
    }

    let (mut cx, mut app) = app_with_page_after("https://example.org/",
        r#"<body style="margin:0"><a href="https://example.invalid/clicked" style="display:block;width:240px;height:60px">Go</a></body>"#,
        |native| native.create_session = |size, config| makepad_web_runtime::PageSession::with_transport(size, config, Destination),
    );

    // Hovering over the link reveals its destination in the page overlay.
    let hover_actions = cx.capture_actions(|cx| {
        app.with_webview(cx, |cx, view| {
            view.native.as_mut().unwrap().input(cx, &mut view.native_surface, wt::WebInputEvent::MouseMove { x: 20.0, y: 20.0 });
            view.after_native(cx);
        });
    });
    app.handle_actions(&mut cx, &hover_actions);
    assert_eq!(
        app.with_webview(&mut cx, |_, view| view.active_info().hovered_url).flatten().as_deref(),
        Some("https://example.invalid/clicked")
    );
    assert!(app.ui.view(&cx, ids!(hover_pill)).visible());
    assert_eq!(app.ui.label(&cx, ids!(hover_url)).text(), "https://example.invalid/clicked");

    // Clicking the link must clear hovered_url and light up loading chrome on the same turn.
    let pending = REPLY.lock().unwrap();
    let click_actions = cx.capture_actions(|cx| {
        app.with_webview(cx, |cx, view| {
            let native = view.native.as_mut().unwrap();
            native.input(cx, &mut view.native_surface, wt::WebInputEvent::MouseDown { x: 20.0, y: 20.0, button: 0, clicks: 1 });
            native.input(cx, &mut view.native_surface, wt::WebInputEvent::MouseUp { x: 20.0, y: 20.0, button: 0 });
            view.after_native(cx);
        });
    });
    app.handle_actions(&mut cx, &click_actions);

    let info = app.with_webview(&mut cx, |_, view| view.active_info()).unwrap();
    assert!(info.loading, "link click enters loading state immediately");
    assert_eq!(info.hovered_url, None, "stale hovered link clears when load starts");
    assert!(!app.ui.view(&cx, ids!(hover_pill)).visible());
    assert_eq!(app.ui.label(&cx, ids!(status_left)).text(), "Loading https://example.invalid/clicked");
    assert!(!app.ui.widget(&cx, ids!(reload_btn)).visible());
    assert!(app.ui.widget(&cx, ids!(stop_btn)).visible());
    assert_eq!(
        app.ui.widget(&cx, ids!(loading_bar)).borrow::<LoadingBar>().unwrap().phase(),
        LoadingBarPhase::Loading
    );
    assert!(app.ui.widget(&cx, ids!(tab_strip)).borrow::<TabStrip>().unwrap().any_loading());

    drop(pending);
    // Clean up the pending worker request.
    app.with_webview(&mut cx, |cx, view| view.stop(cx));
}

#[test]
fn new_tab_without_url_focuses_omnibox() {
    use crate::chrome::TabStripAction;
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    // No engine: the tabs need no pages for the chrome's focus.
    let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    let toolbar = app.ui.widget(&cx, ids!(toolbar));
    let _drawn = crate::settings_page::tests::draw_once(&mut cx, &[toolbar], dvec2(1000.0, 44.0));
    let omnibox = app.ui.text_input(&cx, ids!(omnibox)).area();
    assert!(omnibox.is_valid(&cx), "the toolbar is drawn");
    let mouse = id!(mouse).into();
    let cmd_t = KeyEvent { key_code: KeyCode::KeyT, modifiers: KeyModifiers { logo: true, ..Default::default() }, ..Default::default() };
    let (strip, menu_new_tab) = (app.ui.widget(&cx, ids!(tab_strip)).widget_uid(), app.ui.widget(&cx, ids!(menu_new_tab)).widget_uid());
    // Cmd+T has no press; the + button opens the tab on its press, the ⋮ menu's New tab on its
    // release, both while the mouse is still down.
    for (how, held) in [("Cmd+T", false), ("the + button", true), ("the menu's New tab", true)] {
        cx.set_key_focus(Area::Empty);
        cx.fingers.first_mouse_button = held.then_some((MouseButton::PRIMARY, WindowId(0, 0)));
        let actions = match how {
            "the + button" => cx.capture_actions(|cx| cx.widget_action(strip, TabStripAction::New)),
            "the menu's New tab" => cx.capture_actions(|cx| cx.widget_action(menu_new_tab, ButtonAction::Clicked(Default::default()))),
            _ => { assert!(app.handle_shortcut(&mut cx, &cmd_t)); Default::default() }
        };
        app.handle_actions(&mut cx, &actions);
        assert!(app.focus_omnibox_pending, "{how}: the omnibox asks again on the next frame");
        assert_eq!(cx.next_key_focus(), omnibox, "{how}: the omnibox takes the keys, not the new page");
        assert_eq!(cx.fingers.is_press_keeping_key_focus(mouse), held, "{how}: the release outside the omnibox keeps its focus");
        let frame = NextFrameEvent { time: 1.0, set: [app.focus_frame].into_iter().collect(), ..Default::default() };
        app.handle_event(&mut cx, &Event::NextFrame(frame));
        assert!(!app.focus_omnibox_pending && cx.next_key_focus() == omnibox, "{how}: still the omnibox after its frame");
    }
    cx.fingers.first_mouse_button = None;

    // A touch press on + marks its touch digit to keep focus; early typing before focus_frame is not wiped.
    let touch_digit: DigitId = live_id_num!(touch, 42).into();
    let touch_start = TouchPoint {
        uid: 42, abs: dvec2(10.0, 10.0), state: TouchState::Start, time: 0.0,
        rotation_angle: 0.0, force: 1.0, radius: Default::default(), handled: Default::default(), sweep_lock: Default::default(),
    };
    app.handle_event(&mut cx, &Event::TouchUpdate(TouchUpdateEvent { time: 0.0, window_id: WindowId(0, 0), modifiers: Default::default(), touches: vec![touch_start] }));
    let actions = cx.capture_actions(|cx| cx.widget_action(strip, TabStripAction::New));
    app.handle_actions(&mut cx, &actions);
    assert!(cx.fingers.is_press_keeping_key_focus(touch_digit), "touch + keeps omnibox focus on release");
    app.omnibox_focused = true;
    app.ui.text_input(&cx, ids!(omnibox)).set_text(&mut cx, "g");
    let frame = NextFrameEvent { time: 2.0, set: [app.focus_frame].into_iter().collect(), ..Default::default() };
    app.handle_event(&mut cx, &Event::NextFrame(frame));
    assert_eq!(app.ui.text_input(&cx, ids!(omnibox)).borrow().unwrap().selected_text(), "", "early typing before focus_frame is not selected over");
    assert_eq!(app.with_webview(&mut cx, |_, view| view.tab_count()), Some(4), "each opened a blank tab");
}

#[test]
fn narrow_window_preserves_reload_stop_exclusivity() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));

    app.sync_reload_stop_buttons(&mut cx, true);
    assert!(!app.ui.widget(&cx, ids!(reload_btn)).visible());
    assert!(app.ui.widget(&cx, ids!(stop_btn)).visible());

    let geom = |width: f64| Event::WindowGeomChange(WindowGeomChangeEvent {
        window_id: WindowId(0, 0),
        old_geom: WindowGeom::default(),
        new_geom: WindowGeom { inner_size: dvec2(width, 800.0), ..WindowGeom::default() },
    });
    app.handle_event(&mut cx, &geom(500.0));
    assert!(!app.ui.widget(&cx, ids!(reload_btn)).visible());
    assert!(!app.ui.widget(&cx, ids!(stop_btn)).visible());

    // Widening while still loading restores ONLY stop_btn.
    app.handle_event(&mut cx, &geom(1000.0));
    assert!(!app.ui.widget(&cx, ids!(reload_btn)).visible());
    assert!(app.ui.widget(&cx, ids!(stop_btn)).visible());

    // Finishing load while wide switches back to reload_btn.
    app.sync_reload_stop_buttons(&mut cx, false);
    assert!(app.ui.widget(&cx, ids!(reload_btn)).visible());
    assert!(!app.ui.widget(&cx, ids!(stop_btn)).visible());
}

#[test]
fn page_redraw_retains_the_toolbar_and_status_bar() {
    let (mut cx, app) = app_with_page("https://picture.test/", "<p>Playing</p>");
    let toolbar = app.ui.view(&cx, ids!(toolbar));
    let page = app.ui.view(&cx, ids!(page_layer));
    let status = app.ui.view(&cx, ids!(status_bar));
    let pass = DrawPass::new(&mut cx);
    let mut root = DrawList2d::new(&mut cx);
    let mut paint = |cx: &mut Cx, width| {
        let size = dvec2(width, 666.);
        pass.set_size(cx, size);
        let event = std::mem::take(&mut cx.new_draw_event);
        {
            let mut draw = CxDraw::new(cx, &event);
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_pass(&pass, None);
            root.begin_always(&mut cx);
            cx.begin_root_turtle(size, Layout::flow_down());
            for (view, height) in [(&toolbar, 44.), (&page, 600.), (&status, 22.)] {
                view.draw_walk_all(&mut cx, &mut Scope::empty(), Walk::fixed(width, height));
            }
            cx.end_pass_sized_turtle();
            root.end(&mut cx);
            cx.end_pass(&pass);
        }
        [&toolbar, &page, &status].map(|view| {
            let id = view.borrow().unwrap().draw_list_id().unwrap();
            cx.draw_lists[id].recording_gen
        })
    };
    let [t, p, s] = paint(&mut cx, 800.);
    cx.new_draw_event = DrawEvent::default();
    app.with_webview(&mut cx, |cx, view| view.native_surface.redraw(cx)).unwrap();
    let [t1, p1, s1] = paint(&mut cx, 800.);
    assert_ne!(p1, p);
    assert_eq!((t1, s1), (t, s), "a new video picture only records the page");
    cx.new_draw_event = DrawEvent::default();
    app.ui.text_input(&cx, ids!(omnibox)).set_text(&mut cx, "https://picture.test/next");
    app.ui.label(&cx, ids!(status_right)).set_text(&mut cx, "Ready");
    let [t2, p2, s2] = paint(&mut cx, 800.);
    assert_ne!(t2, t1);
    assert_ne!(s2, s1);
    assert_eq!(p2, p1, "chrome changes retain the page");
    cx.new_draw_event = DrawEvent::default();
    let [t3, _, s3] = paint(&mut cx, 700.);
    assert_ne!(t3, t2);
    assert_ne!(s3, s2);
}

/// An app whose one tab shows `html` at `base_url` in the native engine.
fn app_with_page(base_url: &str, html: &str) -> (Cx, crate::App) {
    app_with_page_after(base_url, html, |_| {})
}

/// [`app_with_page`], with `setup` run on the engine before the page loads.
fn app_with_page_after(base_url: &str, html: &str, setup: impl FnOnce(&mut NativeBackend)) -> (Cx, crate::App) {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    app.with_webview(&mut cx, |cx, view| {
        let mut native = NativeBackend::new(view.uid, false, Default::default());
        setup(&mut native);
        view.native = Some(native);
        let id = view.new_tab(cx, "about:blank", true);
        let command = wt::PageCommand::LoadHtml { base_url: base_url.into(), html: html.into() };
        view.native.as_mut().unwrap().command(cx, &mut view.native_surface, id, command);
        view.native.as_mut().unwrap().sync_viewport(cx, &mut view.native_surface, dvec2(800.0, 600.0), 1.0);
        view.after_native(cx);
    }).unwrap();
    app.refresh_chrome(&mut cx);
    (cx, app)
}

fn pointer_sample(view: &mut WebView, cx: &mut Cx, x: f32, y: f32) {
    let action = WebSurfaceAction::Input(wt::WebInputEvent::MouseMove { x, y });
    assert!(!view.handle_native_action(cx, action), "raw samples wait for dispatch");
}

fn native_frame(view: &mut WebView, cx: &mut Cx) {
    native_frame_at(view, cx, 1.0);
}

/// The display frame at `time` seconds.
fn native_frame_at(view: &mut WebView, cx: &mut Cx, time: f64) {
    let event = Event::NextFrame(NextFrameEvent {
        set: [view.native_frame].into_iter().collect(), time, frame: 1,
    });
    view.handle_native_event(cx, &event, &mut Scope::empty());
}

#[test]
fn pointer_samples_coalesce_on_frames_and_flush_in_input_order() {
    use makepad_web_renderer::SurfaceScrollPhase as Phase;
    let (mut cx, app) = app_with_page("https://pointer.test/",
        "<style>body{margin:0;height:2000px}a{display:block;height:40px}</style>
         <a href='/first'>First</a><a href='/last'>Last</a><input id='editor'>");
    app.with_webview(&mut cx, |cx, view| {
        view.eval_js(cx, "document.addEventListener('mousemove', () => console.log('pointer sample'))".into());
        let deliveries = |view: &WebView| view.console().unwrap().2.iter()
            .filter(|entry| entry.from_page && entry.text.as_ref() == "pointer sample").count();
        pointer_sample(view, cx, 10., 10.);
        let frame = view.native_frame;
        pointer_sample(view, cx, 20., 60.);
        assert!(cx.next_frame_is_pending(frame) && frame == view.native_frame);
        view.handle_native_event(cx, &Event::Signal, &mut Scope::empty());
        assert!(view.wheel_coalescer.has_held_pointer());
        assert_eq!(view.active_hovered_url(), None);
        assert_eq!(deliveries(view), 0);
        native_frame(view, cx);
        assert!(!view.wheel_coalescer.has_held_pointer());
        assert_eq!(view.active_hovered_url(), Some("https://pointer.test/last"));
        assert_eq!(deliveries(view), 1, "one mousemove reaches the DOM at vsync");

        // Even a press outside the undrawn surface must update hover before chrome handles it.
        pointer_sample(view, cx, 10., 10.);
        let press = Event::MouseDown(MouseDownEvent {
            window_id: WindowId(0, 0), abs: dvec2(10., 10.), button: MouseButton::MIDDLE,
            modifiers: KeyModifiers::default(), time: 1.0, handled: Default::default(),
        });
        view.handle_native_event(cx, &press, &mut Scope::empty());
        assert!(!view.wheel_coalescer.has_held_pointer());
        assert_eq!(crate::native_chrome_ux::modifier_link_open(view.active_hovered_url(), true, false, false),
            Some(("https://pointer.test/first".into(), false)));

        pointer_sample(view, cx, 20., 60.);
        let wheel = |is_mouse, phase| WebSurfaceAction::Wheel {
            x: 10., y: 10., dx: 0., dy: 2., phase, is_mouse,
        };
        assert!(view.handle_native_action(cx, wheel(false, Phase::Began)));
        assert_eq!(view.active_hovered_url(), Some("https://pointer.test/last"));
        assert!(view.wheel_coalescer.has_pending_os_event(), "the move preceded the wheel");
        native_frame(view, cx);
        pointer_sample(view, cx, 20., 60.);
        assert!(view.handle_native_action(cx, WebSurfaceAction::Input(wt::WebInputEvent::MouseLeave)));
        assert_eq!(deliveries(view), 4);
        assert_eq!(view.active_hovered_url(), None, "leave follows the move");
        assert!(view.wheel_coalescer.cancel_gesture().is_none(), "the move ended the trackpad gesture");

        view.handle_native_action(cx, wheel(true, Phase::None));
        native_frame(view, cx);
        pointer_sample(view, cx, 10., 10.);
        native_frame(view, cx);
        assert!(view.wheel_coalescer.has_pending(), "moving the pointer preserves the smooth coast");
        assert!(view.wheel_coalescer.has_held_pointer(), "the move waits for the coast");
        view.eval_js(cx, "document.addEventListener('mousemove', e => console.log(e.target.tagName))".into());
        pointer_sample(view, cx, 20., 60.);
        assert!(view.handle_native_action(cx, WebSurfaceAction::ScrollTo { x: 0., y: 500. }));
        assert!(!view.wheel_coalescer.has_held_pointer() && !view.wheel_coalescer.has_pending());
        assert_eq!(deliveries(view), 5, "the scroll bar flushes only the latest move on this turn");
        assert!(view.console().unwrap().2.iter().any(|e| e.from_page && e.text.as_ref() == "A"),
            "the move hits the link before the scroll bar moves it out of view");

        view.eval_js(cx, "document.addEventListener('mousedown', () => console.log('press'))".into());
        pointer_sample(view, cx, 10., 100.);
        view.handle_native_action(cx, WebSurfaceAction::Input(wt::WebInputEvent::MouseDown {
            x: 10., y: 100., button: 0, clicks: 1,
        }));
        let last_inputs: Vec<_> = view.console().unwrap().2.iter().rev()
            .filter(|e| e.from_page && matches!(e.text.as_ref(), "press" | "pointer sample"))
            .take(2).map(|e| e.text.as_ref()).collect();
        assert_eq!(last_inputs, ["press", "pointer sample"], "the DOM sees the move before the press");

        view.eval_js(cx, "const editor = document.getElementById('editor'); editor.focus();
            editor.addEventListener('keydown', () => console.log('editor keydown'));
            editor.addEventListener('input', () => console.log('editor input'));".into());
        for (input, marker) in [
            (wt::WebInputEvent::KeyDown {
                key: "a".into(), code: "KeyA".into(), ctrl: false, alt: false, shift: false, meta: false,
            }, "editor keydown"),
            (wt::WebInputEvent::TextInput { text: "a".into() }, "editor input"),
        ] {
            pointer_sample(view, cx, 20., 60.);
            view.handle_native_action(cx, WebSurfaceAction::Input(input));
            let events: Vec<_> = view.console().unwrap().2.iter().rev()
                .filter(|e| e.from_page && (e.text.as_ref() == marker || e.text.as_ref() == "pointer sample"))
                .take(2).map(|e| e.text.as_ref()).collect();
            assert_eq!(events, [marker, "pointer sample"], "the DOM sees the move before {marker}");
            assert!(!view.wheel_coalescer.has_held_pointer());
        }
    }).unwrap();
}

#[test]
fn drag_reaches_the_page_before_the_tick_and_coalesces_later_samples() {
    let (mut cx, app) = app_with_page("https://pointer.test/", "<style>body{margin:0;height:300px}</style><body>Drag</body>");
    app.with_webview(&mut cx, |cx, view| {
        view.eval_js(cx, "document.addEventListener('mousemove', e => console.log('drag ' + e.clientX));
            document.addEventListener('mouseup', () => console.log('drag end'))".into());
        let log = |view: &WebView| view.console().unwrap().2.iter()
            .filter(|e| e.from_page && e.text.starts_with("drag ")).map(|e| e.text.to_string()).collect::<Vec<_>>();
        view.handle_native_action(cx, WebSurfaceAction::Input(wt::WebInputEvent::MouseDown {
            x: 10., y: 20., button: 0, clicks: 1,
        }));
        assert!(view.handle_native_action(cx, WebSurfaceAction::Input(wt::WebInputEvent::MouseMove { x: 20., y: 20. })));
        assert!(cx.next_frame_is_pending(view.native_frame));
        pointer_sample(view, cx, 30., 20.);
        pointer_sample(view, cx, 40., 20.);
        assert_eq!(log(view), ["drag 20"]);
        native_frame(view, cx);
        assert_eq!(log(view), ["drag 20", "drag 40"]);
        pointer_sample(view, cx, 50., 20.);
        view.handle_native_action(cx, WebSurfaceAction::Input(wt::WebInputEvent::MouseUp { x: 50., y: 20., button: 0 }));
        assert_eq!(log(view), ["drag 20", "drag 40", "drag 50", "drag end"]);
        assert!(!view.wheel_coalescer.has_held_pointer());
    }).unwrap();
}

#[test]
fn mouse_wheel_listeners_get_one_delta_before_the_first_frame_scroll() {
    use makepad_web_renderer::SurfaceScrollPhase;
    for scenes in [true, false] {
        let (mut cx, app) = app_with_page_after("https://wheel.test/",
            "<style>body{margin:0;height:3000px}#pad{position:relative;overflow:hidden;height:120px}</style>
             <div id='pad'><div style='height:1000px'>clipped</div></div><script>
             document.getElementById('pad').addEventListener('wheel', e => e.preventDefault(), {passive:false});
             window.addEventListener('wheel', e => { e.preventDefault(); console.log('wheel ' + e.deltaY + '/' + scrollY) });
             </script>", |n| n.scenes = scenes);
        app.with_webview(&mut cx, |cx, view| {
            let id = view.active_id().unwrap();
            let wheel = |y, dy| WebSurfaceAction::Wheel {
                x: 10., y, dx: 0., dy, phase: SurfaceScrollPhase::None, is_mouse: true,
            };
            let shown = |view: &WebView| makepad_web_renderer::web_surface::scroll_offset_of(view.native_surface.display_list().unwrap()).y;
            view.handle_native_action(cx, wheel(20., 32.));
            native_frame(view, cx);
            assert!(!view.wheel_coalescer.has_pending());
            assert_eq!(shown(view), 0., "the element canceled the whole notch");

            view.handle_native_action(cx, wheel(20., 7.));
            assert!(view.handle_native_action(cx, wheel(200., 5.)), "the old target gets its wheel before a new target");
            view.native.as_mut().unwrap().settle_each_turn = false;
            for _ in 1..8 { view.handle_native_action(cx, wheel(200., 5.)); }
            assert!(view.flush_wheel_at(cx, 1.02));
            // The passive window listener neither stalls the compositor nor stops the notch gliding.
            let first = shown(view);
            assert!(first > 0. && first < 40., "the first frame starts the glide: {first}, scenes={scenes}");
            let mut now = 1.02;
            while view.wheel_coalescer.has_pending() {
                let before = shown(view);
                now += 1. / 120.;
                view.flush_wheel_at(cx, now);
                assert!(shown(view) >= before);
            }
            assert!((shown(view) - 40.).abs() < 0.01, "the glide sums its steps: {}", shown(view));
            let native = view.native.as_mut().unwrap();
            native.settle_each_turn = true;
            native.settle_tab(cx, &mut view.native_surface, id);
            let events: Vec<_> = view.console().unwrap().2.iter().filter(|e| e.from_page && e.text.starts_with("wheel "))
                .map(|e| e.text.to_string()).collect();
            assert_eq!(events, ["wheel 32/0", "wheel 7/0", "wheel 40/0"], "one event per notch, whole, ahead of the glide; scenes={scenes}");
        }).unwrap();
    }
}

#[test]
fn vertical_wheels_through_a_skewed_pane_keep_both_handoffs() {
    use makepad_web_renderer::SurfaceScrollPhase;
    for scenes in [false, true] {
        let (mut cx, app) = app_with_page_after("https://wheel.test/",
            "<!doctype html><style>body{margin:0;height:3000px}
             #wrap{width:80px;transform-origin:0 0;transform:matrix(1,1,1,2,0,0)}
             #pane{width:80px;height:80px;overflow:auto}</style>
             <div id=wrap><div id=pane><div style='height:90px'></div></div></div><script>
             var calls=0; pane.addEventListener('wheel',()=>calls++,{passive:false});
             </script>", |n| n.scenes = scenes);
        app.with_webview(&mut cx, |cx, view| {
            let wheel = || WebSurfaceAction::Wheel {
                x: 40., y: 60., dx: 0., dy: 10., phase: SurfaceScrollPhase::None, is_mouse: true,
            };
            assert_eq!(view.native.as_ref().unwrap().wheel_coalescing(&view.native_surface, wt::Point::new(40., 60.)),
                wt::input::WheelCoalescing::Separate);
            view.set_smooth_scroll(cx, false);
            view.handle_native_action(cx, wheel());
            assert!(view.handle_native_action(cx, wheel()));
            native_frame(view, cx);
            // The pane fills on the first step, whose remainder points
            // up at the root limit. Only the second step scrolls it down.
            view.eval_js(cx, "console.log('handoffs '+[calls,pane.scrollTop,scrollY].join())".into());
            assert!(view.console().unwrap().2.iter().any(|e| e.from_page && e.text.as_ref() == "handoffs 2,10,10"),
                "scenes={scenes}");
        }).unwrap();
    }
}

#[test]
fn phased_wheels_keep_their_targets_and_reverse_at_the_scroll_limit() {
    use makepad_web_renderer::SurfaceScrollPhase as Phase;
    let (mut cx, app) = app_with_page("https://wheel.test/",
        "<style>body{margin:0;height:3000px}article{height:100px}</style>
         <article id='pad'></article><script>
         document.getElementById('pad').addEventListener('wheel', e => {
             console.log('blocked ' + e.deltaY); e.preventDefault();
         }, {passive:false});</script>");
    app.with_webview(&mut cx, |cx, view| {
        let wheel = |y, dy, phase| WebSurfaceAction::Wheel { x: 10., y, dx: 0., dy, phase, is_mouse: false };
        view.handle_native_action(cx, wheel(20., -30., Phase::Began));
        assert!(view.handle_native_action(cx, wheel(200., -20., Phase::Changed)));
        assert!(view.console().unwrap().2.iter().any(|e| e.from_page && e.text.as_ref() == "blocked -30"));
        assert!(view.handle_native_action(cx, wheel(200., 15., Phase::Changed)));
        assert!(view.wheel_coalescer.is_gesture_active());
        view.handle_native_action(cx, wheel(200., 0., Phase::Ended));
        native_frame(view, cx);
        assert_eq!(makepad_web_renderer::web_surface::scroll_offset_of(view.native_surface.display_list().unwrap()).y, 15.);
        assert!(!view.wheel_coalescer.is_gesture_active());
    }).unwrap();
}

#[test]
fn mouse_wheel_and_scrollbar_both_advance_before_site_acknowledgement() {
    let (mut cx, app) = app_with_page_after("https://wheel.test/",
        "<style>body{margin:0;height:3000px}article{transform:translateX(1px)}
         header{position:sticky;top:0;height:32px;background:orange}
         section{height:320px;overflow:hidden}aside{position:fixed;top:0;height:160px;width:200px;background:teal}</style>
         <article><header>Title</header><section><div style='height:1200px'>clipped</div></section></article>
         <aside>overlay</aside>", |n| n.scenes = true);
    app.with_webview(&mut cx, |cx, view| {
        view.native.as_mut().unwrap().settle_each_turn = false;
        let shown = |view: &WebView| makepad_web_renderer::web_surface::scroll_offset_of(view.native_surface.display_list().unwrap()).y;
        view.handle_native_action(cx, WebSurfaceAction::Wheel {
            x: 100., y: 80., dx: 0., dy: 32., phase: makepad_web_renderer::SurfaceScrollPhase::None, is_mouse: true,
        });
        assert!(cx.next_frame_is_pending(view.native_frame));
        assert!(view.flush_wheel_at(cx, 1.));
        assert!(shown(view) > 0. && shown(view) < 32., "the first tick visibly starts a smooth notch");
        assert_eq!(view.native_surface.compositor().pending_wheel_seq, 0);
        view.handle_native_action(cx, WebSurfaceAction::ScrollTo { x: 0., y: 900. });
        assert_eq!(shown(view), 900.);
        assert!(!view.wheel_coalescer.has_pending());
    }).unwrap();
}

/// A hand on the mouse nudges it while the wheel turns, and most pages have a passive wheel
/// listener (one on `window` is passive by default). Like a dragged scroll bar, the page moves on
/// every display frame through both, and the listener hears each frame's notch once, whole.
#[test]
fn mouse_wheel_glides_through_pointer_jitter_and_passive_listeners() {
    use makepad_web_renderer::SurfaceScrollPhase;
    let listener = "<script>addEventListener('wheel', e => console.log('heard ' + e.deltaY))</script>";
    for (scenes, script) in [(true, ""), (true, listener), (false, listener)] {
        let (mut cx, app) = app_with_page_after("https://wheel.test/",
            &format!("<style>body{{margin:0;height:5000px}}</style>{script}"), |n| n.scenes = scenes);
        app.with_webview(&mut cx, |cx, view| {
            let shown = |view: &WebView| makepad_web_renderer::web_surface::scroll_offset_of(view.native_surface.display_list().unwrap()).y;
            let wheel = |x| WebSurfaceAction::Wheel { x, y: 100., dx: 0., dy: 32., phase: SurfaceScrollPhase::None, is_mouse: true };
            let (mut x, mut now, mut moving) = (100., 1., 0);
            for _ in 0..4 {
                // Two wheel events of a frame, the mouse nudged half a point between them and again
                // before the frame: none of it hands the page a whole notch at once.
                for _ in 0..2 {
                    assert!(!view.handle_native_action(cx, wheel(x)), "scenes={scenes} {script}");
                    x += 0.5;
                    assert!(!view.handle_native_action(cx, WebSurfaceAction::Input(wt::WebInputEvent::MouseMove { x, y: 100. })));
                }
                for frame in 0..6 {
                    let before = shown(view);
                    now += 1. / 120.;
                    native_frame_at(view, cx, now);
                    if frame == 0 && before == 0. { assert!(shown(view) > 0. && shown(view) < 64., "the first frame starts a glide"); }
                    moving += usize::from(shown(view) > before);
                }
            }
            assert_eq!(moving, 24, "every display frame moves the page; scenes={scenes} {script}");
            while view.wheel_coalescer.has_pending() {
                now += 1. / 120.;
                native_frame_at(view, cx, now);
            }
            assert!((shown(view) - 256.).abs() < 0.01, "no notch is lost: {}", shown(view));
            let id = view.active_id().unwrap();
            view.native.as_mut().unwrap().settle_tab(cx, &mut view.native_surface, id);
            let heard: Vec<_> = view.console().unwrap().2.iter().filter(|e| e.from_page && e.text.starts_with("heard "))
                .map(|e| e.text.to_string()).collect();
            assert_eq!(heard.len(), if script.is_empty() { 0 } else { 4 });
            assert!(heard.iter().all(|e| e == "heard 64"), "{heard:?}");
            // Every frame of a glide asks for the next one by itself, until it settles.
            let from = shown(view);
            view.handle_native_action(cx, wheel(x));
            for frame in 0.. {
                assert!(cx.next_frame_is_pending(view.native_frame), "frame {frame} is armed");
                now += 1. / 120.;
                // The frame that was asked for went out: a glide has to ask for another.
                view.native_frame = NextFrame(u64::MAX);
                native_frame_at(view, cx, now);
                if !view.wheel_coalescer.has_pending() { break; }
            }
            assert!((shown(view) - from - 32.).abs() < 0.01);
            // A scroll key takes over from the glide; another key leaves it be.
            view.handle_native_action(cx, wheel(x));
            now += 1. / 120.;
            native_frame_at(view, cx, now);
            let key = |key: &str| WebSurfaceAction::Input(wt::WebInputEvent::KeyDown {
                key: key.into(), code: key.into(), ctrl: false, alt: false, shift: false, meta: false,
            });
            view.handle_native_action(cx, key("Shift"));
            assert!(view.wheel_coalescer.has_pending());
            view.handle_native_action(cx, key("ArrowUp"));
            assert!(!view.wheel_coalescer.has_pending());
        }).unwrap();
    }
}

/// Notches glide the same on every kind of page: with frames in it, over an inner scroller, past
/// a listener that could cancel them but does not, and over a frame the wheel passes through.
#[test]
fn notches_glide_on_pages_with_frames_scrollers_and_listeners() {
    use makepad_web_renderer::SurfaceScrollPhase;
    let frame = "<iframe style='position:absolute;left:500px;top:40px;width:200px;height:120px;border:0' srcdoc='<p>ad</p>'></iframe>";
    let pane = "<div style='position:absolute;left:20px;top:300px;width:300px;height:200px;overflow:auto'><p style='height:3000px'>chat</p></div>";
    let polite = "<script>document.querySelector('main').addEventListener('wheel', e => console.log('heard ' + e.deltaY), {passive:false})</script>";
    let blocking = "<script>document.querySelector('main').addEventListener('wheel', e => e.preventDefault(), {passive:false})</script>";
    for (name, extra, at, moves) in [
        ("a frame elsewhere", frame.to_string(), (400., 250.), true),
        ("an inner scroller beside a frame", format!("{frame}{pane}"), (100., 400.), true),
        ("a scroller the page brings under the pointer", pane.to_string(), (100., 240.), true),
        ("over a frame", frame.to_string(), (600., 100.), true),
        ("a listener that cancels nothing", polite.to_string(), (400., 250.), true),
        ("a listener that cancels", blocking.to_string(), (400., 250.), false),
    ] {
        for hz in [60., 120.] {
            let (mut cx, app) = app_with_page("https://wheel.test/",
                &format!("<!doctype html><style>body{{margin:0}}main{{height:5000px}}</style><main>tall</main>{extra}"));
            app.with_webview(&mut cx, |cx, view| {
                // Every container's offset, the document's first.
                let offsets = |view: &WebView| -> Vec<f32> {
                    view.native_surface.display_list().unwrap().items.iter().filter_map(|item| match item {
                        wt::DisplayItem::PushScroll { offset, .. } => Some(offset.y),
                        _ => None,
                    }).collect()
                };
                let wheel = |dy| WebSurfaceAction::Wheel { x: at.0, y: at.1, dx: 0., dy, phase: SurfaceScrollPhase::None, is_mouse: true };
                let px = 32. * wheel_scale(cx.os_type());
                let (mut now, mut before, mut steps) = (1., 0., Vec::new());
                for frame in 0..200 {
                    // Four quick turns of two events each.
                    if frame < 12 && frame % 3 == 0 { for _ in 0..2 { view.handle_native_action(cx, wheel(32.)); } }
                    now += 1. / hz;
                    native_frame_at(view, cx, now);
                    let to: f32 = offsets(view).iter().sum();
                    steps.push(to - before);
                    before = to;
                }
                if !moves { return assert!(steps.iter().all(|&s| s == 0.), "{name}: {steps:?}"); }
                assert_eq!(before, px * 8., "{name} at {hz} Hz: every pixel arrives");
                assert_eq!(offsets(view).iter().filter(|&&y| y != 0.).count(), 1, "{name}: one container keeps the wheel");
                let first = steps.iter().position(|&s| s != 0.).unwrap();
                let last = steps.iter().rposition(|&s| s != 0.).unwrap();
                assert!(first <= 1, "{name}: moves within a frame of the page's answer: {steps:?}");
                assert!(steps[first..=last].iter().all(|&s| s > 0.), "{name} at {hz} Hz never stops or turns: {steps:?}");
                assert!(last - first > 20 && steps[first..=last].iter().all(|&s| s < px * 2.), "{name} at {hz} Hz glides: {steps:?}");
                let heard = view.console().unwrap().2.iter().filter(|e| e.from_page && e.text.starts_with("heard ")).count();
                assert_eq!(heard, if extra == polite { 4 } else { 0 }, "{name}: each frame's notch is heard once");
                // A press while a notch glides, or is still at the page, stops the page there.
                view.handle_native_action(cx, wheel(32.));
                native_frame_at(view, cx, now + 1. / hz);
                native_frame_at(view, cx, now + 2. / hz);
                view.handle_native_action(cx, WebSurfaceAction::Input(wt::WebInputEvent::MouseDown { x: at.0, y: at.1, button: 0, clicks: 1 }));
                let stopped = offsets(view);
                for frame in 3..9 { native_frame_at(view, cx, now + f64::from(frame) / hz); }
                assert_eq!(offsets(view), stopped, "{name}: a press stops the glide");
            }).unwrap();
        }
    }
}

#[test]
fn a_scroll_gesture_settles_hover_once_where_the_pointer_rests() {
    use makepad_web_renderer::SurfaceScrollPhase as Phase;
    let (mut cx, app) = app_with_page("https://gesture.test/",
        "<style>body{margin:0;height:3000px}div{height:100px}</style>
         <div id='a'></div><div id='b'></div><div id='c'></div><div id='d'></div>");
    app.with_webview(&mut cx, |cx, view| {
        view.eval_js(cx, "document.addEventListener('mouseover', e => console.log('over ' + e.target.id));
            addEventListener('scroll', () => console.log('scrolled ' + scrollY))".into());
        let logged = |view: &WebView, prefix: &str| -> Vec<String> {
            view.console().unwrap().2.iter().filter(|e| e.from_page && e.text.starts_with(prefix)).map(|e| e.text.to_string()).collect()
        };
        let wheel = |phase, dy| WebSurfaceAction::Wheel { x: 10., y: 50., dx: 0., dy, phase, is_mouse: false };
        pointer_sample(view, cx, 10., 50.);
        native_frame(view, cx);
        view.handle_native_action(cx, wheel(Phase::Began, 100.));
        native_frame(view, cx);
        assert_eq!(logged(view, "scrolled").last().map(String::as_str), Some("scrolled 100"));
        // The page's pointer, (10, 50), now rests over `b`; the user's moves on to `d`.
        view.native_frame = NextFrame::default();
        pointer_sample(view, cx, 10., 250.);
        assert!(!cx.next_frame_is_pending(view.native_frame), "a move the gesture holds back wakes no frame");
        view.handle_native_action(cx, wheel(Phase::Ended, 0.));
        assert!(cx.next_frame_is_pending(view.native_frame), "the gesture's end does");
        native_frame(view, cx);
        assert!(!view.wheel_coalescer.has_held_pointer());
        assert_eq!(logged(view, "over"), ["over a", "over d"], "hover settles once, at the resting pointer");
        // A gesture that begins and ends within one frame while the pointer moves back up:
        // hover follows the move at the new scroll (`c`), never the old pointer's place.
        view.handle_native_action(cx, wheel(Phase::Began, 100.));
        pointer_sample(view, cx, 10., 50.);
        view.handle_native_action(cx, wheel(Phase::Ended, 0.));
        native_frame(view, cx);
        assert_eq!(logged(view, "scrolled").last().map(String::as_str), Some("scrolled 200"));
        assert_eq!(logged(view, "over"), ["over a", "over d", "over c"], "hover settles once more, at the resting pointer");
    }).unwrap();
}

#[test]
fn tab_and_navigation_commands_flush_moves_to_the_originating_page() {
    let (mut cx, app) = app_with_page("https://pointer.test/", "<p>Original page</p>");
    app.with_webview(&mut cx, |cx, view| {
        let first = view.active_id().unwrap();
        view.eval_js(cx, "document.addEventListener('mousemove', () => console.log('old page move'))".into());
        pointer_sample(view, cx, 10., 10.);
        let other = view.new_tab(cx, "about:blank", false);
        assert!(view.wheel_coalescer.has_held_pointer(), "opening a background tab preserves the queued move");
        view.native.as_mut().unwrap().command(cx, &mut view.native_surface, other, wt::PageCommand::LoadHtml {
            base_url: "https://animation.test/".into(),
            html: "<script>requestAnimationFrame(() => console.log('shown frame'))</script>".into(),
        });
        // The outstanding pointer frame must not mask a missing wakeup for the new active tab.
        view.native_frame = NextFrame::default();
        view.activate(cx, other);
        assert!(!view.wheel_coalescer.has_held_pointer());
        assert!(view.native.as_ref().unwrap().console(first).unwrap().1.iter()
            .any(|entry| entry.from_page && entry.text.as_ref() == "old page move"));
        assert!(cx.next_frame_is_pending(view.native_frame), "activate schedules the new tab's rAF");
        native_frame(view, cx);
        assert!(view.console().unwrap().2.iter()
            .any(|entry| entry.from_page && entry.text.as_ref() == "shown frame"));

        pointer_sample(view, cx, 10., 10.);
        view.activate_offset(cx, -1);
        assert!(!view.wheel_coalescer.has_held_pointer());
        pointer_sample(view, cx, 11., 11.);
        view.activate_index(cx, 1);
        assert!(!view.wheel_coalescer.has_held_pointer());
        pointer_sample(view, cx, 12., 12.);
        let departing = view.new_tab(cx, "about:blank", true);
        assert!(!view.wheel_coalescer.has_held_pointer());
        let navigate = |view: &mut WebView, cx: &mut Cx| view.navigate(cx, "data:text/html,new");
        for (marker, command) in [("before navigate", navigate as fn(&mut WebView, &mut Cx)),
            ("before reload", WebView::reload)] {
            view.native.as_mut().unwrap().command(cx, &mut view.native_surface, departing, wt::PageCommand::LoadHtml {
                base_url: "about:blank".into(),
                html: format!("<body style='margin:0'><p>Ready</p>
                    <script>document.addEventListener('mousemove', () => console.log('{marker}'))</script>"),
            });
            pointer_sample(view, cx, 13., 13.);
            command(view, cx);
            assert!(!view.wheel_coalescer.has_held_pointer());
            assert!(view.console().unwrap().2.iter().any(|e| e.from_page && e.text.as_ref() == marker),
                "the previous document received the move {marker}");
        }
        for command in [WebView::go_back, WebView::go_forward, WebView::stop] {
            pointer_sample(view, cx, 14., 14.);
            command(view, cx);
            assert!(!view.wheel_coalescer.has_held_pointer());
        }
        view.activate(cx, first);
        view.eval_js(cx, "document.addEventListener('mousemove', () => { document.cookie = 'moved=1; Path=/' })".into());
        assert_eq!(view.native.as_ref().unwrap().cookie_count_for_host("pointer.test"), 0);
        pointer_sample(view, cx, 15., 15.);
        view.close_tab(cx, first);
        assert!(!view.wheel_coalescer.has_held_pointer());
        assert_eq!(view.native.as_ref().unwrap().cookie_count_for_host("pointer.test"), 1,
            "the closing page received the move before its session ended");
        pointer_sample(view, cx, 16., 16.);
        view.shutdown_all(cx);
        assert!(!view.wheel_coalescer.has_held_pointer());
    }).unwrap();
}

#[test]
fn page_zoom_shortcuts_relayout_clamp_and_reset() {
    let (mut cx, mut app) = app_with_page("https://zoom.test/", "<p>zoom me</p>");
    let ctrl = |key_code| KeyEvent { key_code, modifiers: KeyModifiers { control: true, ..KeyModifiers::default() }, ..KeyEvent::default() };
    let state = |cx: &mut Cx, app: &mut crate::App| app.with_webview(cx, |_, view| {
        let id = view.active_id().unwrap();
        (view.active_info().zoom.unwrap(), view.native.as_ref().unwrap().latest_frame(id).unwrap().viewport.width)
    }).unwrap();
    assert_eq!(state(&mut cx, &mut app), (1.0, 800.0));
    assert!(!app.ui.widget(&cx, ids!(zoom_chip)).visible(), "no badge at 100%");

    assert!(app.handle_shortcut(&mut cx, &ctrl(KeyCode::Equals)), "Ctrl+= is the browser's");
    let (zoom, width) = state(&mut cx, &mut app);
    assert_eq!(zoom, 1.1);
    assert!((width - 800.0 / 1.1).abs() < 0.5, "the page is laid out for the area divided by the zoom: {width}");
    assert!(app.ui.widget(&cx, ids!(zoom_chip)).visible() && app.ui.button(&cx, ids!(zoom_chip)).text() == "110%", "the badge shows it");

    for _ in 0..30 { app.handle_shortcut(&mut cx, &ctrl(KeyCode::Equals)); }
    assert_eq!(state(&mut cx, &mut app).0, crate::zoom::MAX, "zooming in stops at the top level");
    app.handle_shortcut(&mut cx, &ctrl(KeyCode::Key0));
    assert_eq!(state(&mut cx, &mut app), (1.0, 800.0), "Ctrl+0 resets the zoom and the layout");
    assert!(!app.ui.widget(&cx, ids!(zoom_chip)).visible());
    app.handle_shortcut(&mut cx, &ctrl(KeyCode::Minus));
    assert_eq!(state(&mut cx, &mut app).0, 0.9);
}

#[test]
fn an_input_methods_composition_reaches_the_page() {
    let (mut cx, app) = app_with_page("https://ime.test/", "<p id='editor' contenteditable>&gt; </p><input id='field'>");
    app.with_webview(&mut cx, |cx, view| {
        view.eval_js(cx, "for (const type of ['compositionstart', 'compositionupdate', 'compositionend'])
                document.addEventListener(type, e => console.log(type + ':' + e.data));
            document.getElementById('editor').focus();
            getSelection().selectAllChildren(document.getElementById('editor'));
            getSelection().collapseToEnd();".into());
        let compose = |view: &mut WebView, cx: &mut Cx| for input in [
            wt::WebInputEvent::CompositionStart,
            wt::WebInputEvent::CompositionUpdate { text: "に".into() },
            wt::WebInputEvent::CompositionUpdate { text: "にほん".into() },
            wt::WebInputEvent::CompositionEnd { text: "日本".into() },
        ] {
            assert!(view.handle_native_action(cx, WebSurfaceAction::Input(input)));
        };
        compose(view, cx);
        view.eval_js(cx, "document.getElementById('field').focus()".into());
        compose(view, cx);
        view.eval_js(cx, "console.log(document.getElementById('editor').textContent + '|' + document.getElementById('field').value)".into());
        let logged: Vec<_> = view.console().unwrap().2.iter().filter(|e| e.from_page).map(|e| e.text.to_string())
            .filter(|text| !text.contains("favicon")).collect();
        assert_eq!(logged, [
            "compositionstart:", "compositionupdate:に", "compositionupdate:にほん", "compositionend:日本",
            "compositionstart:", "compositionupdate:に", "compositionupdate:にほん", "compositionend:日本",
            "> 日本|日本",
        ]);
    }).unwrap();
}

#[test]
fn stop_and_revoke_and_the_site_card_reset_to_ask() {
    use crate::site_perms_ui::{PermKind, PermState, SitePermsCommand};
    use wt::rtc::{MediaDeviceKind::{AudioInput, VideoInput}, PermissionScope};
    let (mut cx, app) = app_with_page("https://cam.test/call", "<p>call</p>");
    let origin = "https://cam.test";
    app.with_webview(&mut cx, |cx, view| {
        let store = view.native.as_ref().unwrap().rtc.1.clone();
        store.set(origin, VideoInput, PermissionScope::AllowOrigin);
        store.set(origin, AudioInput, PermissionScope::AllowOrigin);
        view.media_command(cx, crate::media_ui::MediaUiCommand::StopCapture);
        assert_eq!((store.get(origin, VideoInput), store.get(origin, AudioInput)), (None, None),
            "Stop & Revoke leaves the site asking again, not blocked for good");

        let perms = view.site_perms().expect("an https page has site permissions");
        assert_eq!(perms.host, "cam.test");
        let state = |view: &WebView, kind| view.site_perms().unwrap().rows.iter().find(|r| r.0 == kind).map(|r| r.1);
        assert_eq!(state(view, PermKind::ClipboardRead), Some(PermState::Ask), "clipboard read starts asking");
        view.site_perm_command(cx, SitePermsCommand::Press(PermKind::ClipboardRead));
        assert_eq!(state(view, PermKind::ClipboardRead), Some(PermState::Allowed));
        if cfg!(feature = "rtc") {
            store.set(origin, VideoInput, PermissionScope::Denied);
            assert_eq!(state(view, PermKind::Camera), Some(PermState::Blocked));
            view.site_perm_command(cx, SitePermsCommand::Press(PermKind::Camera));
            assert_eq!((state(view, PermKind::Camera), store.get(origin, VideoInput)), (Some(PermState::Ask), None), "a block goes back to Ask");
        }
        view.site_perm_command(cx, SitePermsCommand::ResetAll);
        assert!(view.site_perms().unwrap().rows.iter().all(|&(kind, state)| state == crate::site_perms_ui::default_state(kind)),
            "reset puts every row back to its default");
    }).unwrap();
}

#[cfg(feature = "audio")]
#[test]
fn a_refused_audio_context_shows_the_blocked_chip_until_allowed() {
    let page = "<script>try { new AudioContext(); } catch (e) { document.title = e.name; }</script>";
    // WebAudio is on for every site by default: the Settings switch turns that off first.
    let (mut cx, mut app) = app_with_page_after("https://sound.test/", page, |native| native.web_audio.1.set_default_allow(false));
    let turn = |cx: &mut Cx, app: &mut crate::App| {
        app.with_webview(cx, |cx, view| {
            let id = view.active_id().unwrap();
            view.native.as_mut().unwrap().settle_idle(cx, &mut view.native_surface, id, std::time::Duration::from_secs(2));
            view.after_native(cx);
        });
        app.refresh_chrome(cx);
    };
    turn(&mut cx, &mut app);
    assert_eq!(app.with_webview(&mut cx, |_, view| view.active_info().title).unwrap(), "NotAllowedError", "the site has no grant");
    let chip = app.ui.button(&cx, ids!(audio_chip));
    assert!(chip.visible() && chip.text() == "Audio blocked", "the omnibox shows the refused WebAudio: {:?}", chip.text());
    // A press on the chip allows the site and reloads the page.
    app.with_webview(&mut cx, |cx, view| view.media_command(cx, crate::media_ui::MediaUiCommand::ToggleWebAudio));
    turn(&mut cx, &mut app);
    assert_eq!(app.ui.button(&cx, ids!(audio_chip)).text(), "Audio on");
}

#[cfg(feature = "audio")]
#[test]
fn a_page_that_never_runs_web_audio_shows_no_audio_chip() {
    // WebAudio is on for every site by default: that alone is no reason for a chip.
    let (mut cx, mut app) = app_with_page("https://quiet.test/", "<title>quiet</title><p>Nothing to hear</p>");
    let audio = app.with_webview(&mut cx, |cx, view| {
        let id = view.active_id().unwrap();
        view.native.as_mut().unwrap().settle_idle(cx, &mut view.native_surface, id, std::time::Duration::from_secs(2));
        view.after_native(cx);
        view.native.as_ref().unwrap().media_status(id).unwrap().audio
    }).unwrap();
    app.refresh_chrome(&mut cx);
    assert!(audio.web_audio && audio.by_default, "the site has WebAudio by default: {audio:?}");
    assert_eq!(app.with_webview(&mut cx, |_, view| view.active_info().title).unwrap(), "quiet");
    assert!(!app.ui.button(&cx, ids!(audio_chip)).visible(), "no chip for a page without sound");
}

#[test]
fn download_action_wires_runtime_event_to_download_manager() {
    let (mut cx, mut app) = app_with_page("https://example.test/downloads",
        "<style>body{margin:0}a{display:block;width:100px;height:40px}</style>\
         <a download=report.txt href='data:text/plain,report%20contents'>Save report</a>");
    let dir = std::env::temp_dir().join(format!("browser-download-action-{}", std::process::id()));
    app.downloads = crate::downloads::DownloadManager::load(dir.clone(), None);
    let actions = cx.capture_actions(|cx| {
        app.with_webview(cx, |cx, view| {
            let id = view.active_id().unwrap();
            let native = view.native.as_mut().unwrap();
            let surface = &mut view.native_surface;
            native.input(cx, surface, wt::WebInputEvent::MouseDown { x: 10., y: 10., button: 0, clicks: 1 });
            native.input(cx, surface, wt::WebInputEvent::MouseUp { x: 10., y: 10., button: 0 });
            native.settle_idle(cx, surface, id, std::time::Duration::from_secs(2));
            view.after_native(cx);
        });
    });
    app.handle_actions(&mut cx, &actions);
    app.downloads.wait_for_completion();
    app.sync_download_bar(&mut cx);
    let [item] = app.downloads.items() else { panic!("expected exactly one download"); };
    assert_eq!(item.state, crate::downloads::DownloadState::Completed);
    assert_eq!(item.filename, "report.txt");
    assert_eq!(item.mime, "text/plain");
    assert_eq!(std::fs::read(&item.saved_path).unwrap(), b"report contents");
    assert!(app.ui.button(&cx, ids!(toolbar_downloads)).visible());
    assert_eq!(app.download_popover.latest(), Some("report.txt"));
    assert_eq!(app.shown_url, "https://example.test/downloads");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn modifier_link_open_rules() {
    use crate::native_chrome_ux::{hover_label, modifier_link_open};
    let url = "https://example.test/result";
    for (middle, primary, shift, activate) in [
        (false, true, false, false), (false, true, true, true),
        (true, false, false, false), (true, false, true, true),
    ] {
        assert_eq!(modifier_link_open(Some(url), middle, primary, shift), Some((url.into(), activate)));
    }
    assert_eq!(modifier_link_open(Some(url), false, false, true), None);
    for hovered in [None, Some("javascript:void(0)"), Some("file:///document"), Some("data:text/html,test")] {
        assert_eq!(modifier_link_open(hovered, true, true, false), None);
    }
    let long = "界".repeat(96);
    assert_eq!(hover_label(&long), long);
    let label = hover_label(&(long + "é"));
    assert_eq!(label.chars().count(), 96);
    assert!(label.ends_with('…'));
}

#[test]
fn classify_url_security_cases() {
    use crate::native_chrome_ux::{classify_url_security, PageSecurity::*};
    for (url, state) in [("https://example.test", Https), ("http://example.test", Http),
        ("http://localhost:8080/", Loopback), ("http://[::1]:8000", Loopback),
        ("http://localhost.example.test", Http), ("about:blank", Local), ("data:text/html,page", Local)] {
        assert_eq!(classify_url_security(url), state, "{url}");
    }
}

#[test]
fn address_warning_is_a_centred_icon_with_a_tip() {
    use makepad_widgets::tip::TipAction;
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    // The toolbar around it keeps its draw list between draws.
    let frame = app.ui.widget(&cx, ids!(omnibox_frame));
    let warning = app.ui.widget(&cx, ids!(address_warning));
    for (url, tip) in [("http://site.test/", "Not Secure"), ("http://me:pw@site.test/", "Not Secure · Login hidden"),
        ("https://me:pw@site.test/", "Login hidden"), ("https://plain.test/", "")] {
        app.ui.text_input(&cx, ids!(omnibox)).set_text(&mut cx, url);
        let _drawn = crate::settings_page::tests::draw_once(&mut cx, &[frame.clone()], dvec2(1000.0, 44.0));
        assert_eq!(warning.visible(), !tip.is_empty(), "{url}");
        if tip.is_empty() { continue }
        let middle = |area: Area| { let r = area.rect(&cx); r.pos.y + r.size.y * 0.5 };
        let row = middle(frame.area());
        for area in [warning.area(), app.ui.view(&cx, ids!(omnibox_badge)).area(), app.ui.text_input(&cx, ids!(omnibox)).area()] {
            assert!((middle(area) - row).abs() < 0.01, "{url}: {} is off the row's middle {row}", middle(area));
        }
        let rect = warning.area().rect(&cx);
        let abs = rect.pos + rect.size * 0.5;
        assert!(crate::site_perms_ui::on_page_info(&cx, &app.ui, abs));
        let hover = |abs| Event::MouseMove(MouseMoveEvent { abs, lock_delta: Default::default(), window_id: WindowId(0, 0), modifiers: Default::default(), time: 0.0, handled: Default::default() });
        let actions = cx.capture_actions(|cx| frame.handle_event(cx, &hover(abs), &mut Scope::empty()));
        let shown = actions.iter().filter_map(|a| a.as_widget_action()).find_map(|a| match a.cast() {
            TipAction::HoverInWith(request) => Some(request.text), _ => None });
        assert_eq!(shown.as_deref(), Some(tip), "{url}");
        frame.handle_event(&mut cx, &hover(dvec2(-9.0, -9.0)), &mut Scope::empty());
    }
}

#[test]
fn clear_cookies_for_host_only_removes_target_site() {
    use crate::site_perms_ui::{self, SitePermsCommand};
    let (mut cx, mut app) = app_with_page("https://www.example.test:8443/account", "<p>Profile</p>");
    app.with_webview(&mut cx, |cx, view| {
        let target = view.active_id().unwrap();
        view.eval_js(cx, "document.cookie='account=1; Path=/account'; document.cookie='shared=1; Domain=example.test; Path=/; Max-Age=86400'".into());
        let other = view.new_tab(cx, "about:blank", true);
        view.native.as_mut().unwrap().command(cx, &mut view.native_surface, other, wt::PageCommand::LoadHtml {
            base_url: "https://example.org/".into(), html: "<p>Another site</p>".into(),
        });
        view.eval_js(cx, "document.cookie='session=2; Path=/'".into());
        view.activate(cx, target);
        let perms = view.site_perms().unwrap();
        assert_eq!(perms.host, "www.example.test");
        assert_eq!(perms.cookie_count, 2, "domain and host-only cookies across all paths and ports");
        assert_eq!(view.native.as_ref().unwrap().cookie_count_for_host("example.org"), 1);
    });
    crate::lazy_panel::ensure(&mut cx, &app.ui, id!(site_perms_layer));
    app.ui.view(&cx, ids!(site_perms)).set_visible(&mut cx, true);
    app.refresh_chrome(&mut cx);
    let button = app.ui.button(&cx, ids!(site_clear_cookies)).widget_uid();
    let actions = cx.capture_actions(|cx| cx.widget_action(button, ButtonAction::Clicked(Default::default())));
    assert_eq!(site_perms_ui::command(&mut cx, &app.ui, &actions), Some(SitePermsCommand::ClearCookies));
    app.handle_actions(&mut cx, &actions);
    assert_eq!(app.ui.label(&cx, ids!(site_cookie_count)).text(), "Site cookies · 0");
    assert_eq!(app.ui.label(&cx, ids!(site_security)).text(), "HTTPS (encrypted transport)");
    app.with_webview(&mut cx, |_, view| {
        let native = view.native.as_ref().unwrap();
        assert_eq!(native.cookie_count_for_host("example.test"), 0);
        assert_eq!(native.cookie_count_for_host("example.org"), 1);
    });
}

/// A page whose document or picture (`/slow.png`) answers only when the test says so.
struct Gated(std::sync::Mutex<std::sync::mpsc::Receiver<()>>);

impl makepad_web_net::NetTransport for Gated {
    fn round_trip(&self, req: &makepad_web_net::RawHttpRequest, _: &makepad_web_net::NetLimits)
        -> Result<makepad_web_net::RawHttpResponse, makepad_web_net::NetError> {
        let (kind, body) = match req.url.path() {
            "/slow.png" => {
                let _ = self.0.lock().unwrap().recv_timeout(std::time::Duration::from_secs(5));
                return Err(makepad_web_net::NetError::NoMockRoute);
            }
            "/favicon.ico" => return Err(makepad_web_net::NetError::NoMockRoute),
            _ => ("text/html", "<title>Slow</title><p>text</p><img src=/slow.png>"),
        };
        let mut res = makepad_web_net::RawHttpResponse::new(200, body);
        res.headers = vec![("Content-Type".into(), kind.into())];
        Ok(res)
    }
}

static GATE: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>> = std::sync::Mutex::new(None);

#[test]
fn switching_tabs_shows_each_tabs_own_load_and_nothing_for_a_loaded_one() {
    use crate::loading::{LoadingBar, LoadingBarPhase::{self, *}};
    use std::time::{Duration, Instant};

    fn bar(cx: &Cx, app: &crate::App) -> (LoadingBarPhase, f64) {
        let widget = app.ui.widget(cx, ids!(loading_bar));
        let bar = widget.borrow::<LoadingBar>().unwrap();
        (bar.phase(), bar.progress())
    }
    fn news(cx: &mut Cx, app: &mut crate::App) {
        app.with_webview(cx, |cx, view| {
            view.native.as_mut().unwrap().drain_events(cx, &mut view.native_surface);
            view.after_native(cx);
        });
        app.refresh_chrome(cx);
    }
    fn until(cx: &mut Cx, app: &mut crate::App, what: &str, done: impl Fn(&WebView) -> bool) {
        let start = Instant::now();
        while !app.with_webview(cx, |_, view| done(view)).unwrap() {
            assert!(start.elapsed() < Duration::from_secs(5), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(1));
            news(cx, app);
        }
    }
    fn show(cx: &mut Cx, app: &mut crate::App, id: TabId) {
        app.with_webview(cx, |cx, view| view.activate(cx, id));
        app.refresh_chrome(cx);
    }

    let (release, gate) = std::sync::mpsc::channel();
    *GATE.lock().unwrap() = Some(gate);
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    let (one, two, slow) = app.with_webview(&mut cx, |cx, view| {
        view.native = Some(NativeBackend::new(view.uid, false, Default::default()));
        let mut page = |view: &mut WebView, url: &str| {
            let id = view.new_tab(cx, "about:blank", true);
            view.native.as_mut().unwrap().command(cx, &mut view.native_surface, id, wt::PageCommand::LoadHtml {
                base_url: url.into(),
                html: "<p>Ready</p><script>document.addEventListener('visibilitychange', () => { document.title = document.hidden })</script>".into(),
            });
            id
        };
        let (one, two) = (page(view, "https://one.test/"), page(view, "https://two.test/"));
        let native = view.native.as_mut().unwrap();
        native.settle_each_turn = false;
        native.create_session = |size, config| makepad_web_runtime::PageSession::with_transport(
            size, config, Gated(std::sync::Mutex::new(GATE.lock().unwrap().take().unwrap())));
        (one, two, view.new_tab(cx, "https://slow.test/", true))
    }).unwrap();
    until(&mut cx, &mut app, "the slow page's text", |view| view.native.as_ref().unwrap().tabs[&slow].chrome.title == "Slow");
    assert_eq!(bar(&cx, &app).0, Loading);

    // Loaded tabs show nothing, whichever way they are reached and whatever their pages do about it.
    for id in [one, two, one, two] {
        show(&mut cx, &mut app, id);
        assert_eq!(bar(&cx, &app), (Idle, 0.0));
        until(&mut cx, &mut app, "visibilitychange", |view| view.native.as_ref().unwrap().tabs[&id].chrome.title == "false");
        assert_eq!(bar(&cx, &app), (Idle, 0.0), "a page's own work in the background is no load");
    }

    // The slow tab's load went on meanwhile.
    let began = app.with_webview(&mut cx, |_, view| {
        let navigation = &mut view.native.as_mut().unwrap().tabs.get_mut(&slow).unwrap().navigation;
        navigation.began -= Duration::from_secs(2);
        navigation.began
    }).unwrap();
    let mut last = 0.7;
    for _ in 0..2 {
        show(&mut cx, &mut app, slow);
        let (phase, progress) = bar(&cx, &app);
        assert!(phase == Loading && progress >= last, "{phase:?} at {progress}, was {last}");
        last = progress;
        show(&mut cx, &mut app, one);
        assert_eq!(bar(&cx, &app), (Idle, 0.0));
    }

    // A page that stops answering offers Stop, but is not loading; its first answer ends that.
    let native_event = |cx: &mut Cx, app: &mut crate::App, event: &dyn Fn(u64) -> makepad_web_runtime::SiteEvent| {
        app.with_webview(cx, |cx, view| {
            let native = view.native.as_mut().unwrap();
            let (key, wire) = (native.tabs[&two].site_key.clone(), native.tabs[&two].wire_id);
            native.site_event(cx, &mut view.native_surface, &key, event(wire));
        });
    };
    native_event(&mut cx, &mut app, &|tab_id| makepad_web_runtime::SiteEvent::Unresponsive { tab_id, elapsed_ms: 3000 });
    show(&mut cx, &mut app, two);
    let info = app.with_webview(&mut cx, |_, view| view.active_info()).unwrap();
    assert!(info.can_stop && !info.loading);
    assert_eq!(bar(&cx, &app), (Idle, 0.0));
    native_event(&mut cx, &mut app, &|tab_id| makepad_web_runtime::SiteEvent::HoverUrl { tab_id, url: None });
    news(&mut cx, &mut app);
    assert!(!app.with_webview(&mut cx, |_, view| view.active_info().can_stop).unwrap());
    assert_eq!(bar(&cx, &app), (Idle, 0.0));

    // The load ends while another tab is shown: coming back shows no bar at all.
    release.send(()).unwrap();
    until(&mut cx, &mut app, "the end of the load", |view| !view.native.as_ref().unwrap().tabs[&slow].loading());
    assert_eq!(app.with_webview(&mut cx, |_, view| view.native.as_ref().unwrap().tabs[&slow].navigation.began).unwrap(), began,
        "one navigation from its start to its end");
    show(&mut cx, &mut app, slow);
    assert_eq!(bar(&cx, &app), (Idle, 0.0));
    app.with_webview(&mut cx, |cx, view| view.shutdown_all(cx));
}
