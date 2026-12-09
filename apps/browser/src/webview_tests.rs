//! The page area's tests: window.open routing, the omnibox submit and link click chrome, a new
//! tab's omnibox focus, the narrow window's reload / stop, page zoom, Stop & Revoke, and the
//! runtime's audio signals.

use super::*;
use makepad_widgets::event::{DigitId, TouchPoint, TouchState, TouchUpdateEvent};

#[test]
fn window_open_routes_actions_to_the_originating_tab() {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    let (opener, active) = app.with_webview(&mut cx, |cx, view| {
        view.native = Some(NativeBackend::new_with_profile_dir(view.uid, false, None));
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
        assert!(view.pending_mouse_move.is_none());
        assert!(view.console().unwrap().2.iter().any(|e| e.from_page && e.text.as_ref() == "before self navigation"),
            "open_from_page delivered the move to the outgoing active document");
    }).unwrap();
}

#[test]
fn omnibox_submit_updates_chrome_and_stop_toggle_immediately() {
    use crate::chrome::TabStrip;
    use crate::loading::{LoadingBar, LoadingBarPhase};

    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    app.with_webview(&mut cx, |cx, view| {
        view.native = Some(NativeBackend::new_with_profile_dir(view.uid, false, None));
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

    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    app.with_webview(&mut cx, |cx, view| {
        view.native = Some(NativeBackend::new_with_profile_dir(view.uid, false, None));
        let id = view.new_tab(cx, "about:blank", true);
        view.native.as_mut().unwrap().command(
            cx,
            &mut view.native_surface,
            id,
            wt::PageCommand::LoadHtml {
                base_url: "https://example.org/".into(),
                html: "<body style=\"margin:0\"><a href=\"https://example.invalid/clicked\" style=\"display:block;width:240px;height:60px\">Go</a></body>".into(),
            },
        );
        view.after_native(cx);
    })
    .unwrap();
    app.refresh_chrome(&mut cx);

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
    let mouse = live_id!(mouse).into();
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
        let mut native = NativeBackend::new_with_profile_dir(view.uid, false, None);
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
    let event = Event::NextFrame(NextFrameEvent {
        set: [view.native_frame].into_iter().collect(), time: 1.0, frame: 1,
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
        assert!(view.pending_mouse_move.is_some());
        assert_eq!(view.active_hovered_url(), None);
        assert_eq!(deliveries(view), 0);
        native_frame(view, cx);
        assert!(view.pending_mouse_move.is_none());
        assert_eq!(view.active_hovered_url(), Some("https://pointer.test/last"));
        assert_eq!(deliveries(view), 1, "one mousemove reaches the DOM at vsync");

        // Even a press outside the undrawn surface must update hover before chrome handles it.
        pointer_sample(view, cx, 10., 10.);
        let press = Event::MouseDown(MouseDownEvent {
            window_id: WindowId(0, 0), abs: dvec2(10., 10.), button: MouseButton::MIDDLE,
            modifiers: KeyModifiers::default(), time: 1.0, handled: Default::default(),
        });
        view.handle_native_event(cx, &press, &mut Scope::empty());
        assert!(view.pending_mouse_move.is_none());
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
        view.eval_js(cx, "document.addEventListener('mousemove', e => console.log(e.target.tagName))".into());
        pointer_sample(view, cx, 20., 60.);
        assert!(view.handle_native_action(cx, WebSurfaceAction::ScrollTo { x: 0., y: 500. }));
        assert!(view.pending_mouse_move.is_none() && !view.wheel_coalescer.has_pending());
        assert_eq!(deliveries(view), 6, "the scroll bar flushes the move on this turn");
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
            assert!(view.pending_mouse_move.is_none());
        }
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
        assert!(view.pending_mouse_move.is_some(), "opening a background tab preserves the queued move");
        view.native.as_mut().unwrap().command(cx, &mut view.native_surface, other, wt::PageCommand::LoadHtml {
            base_url: "https://animation.test/".into(),
            html: "<script>requestAnimationFrame(() => console.log('shown frame'))</script>".into(),
        });
        // The outstanding pointer frame must not mask a missing wakeup for the new active tab.
        view.native_frame = NextFrame::default();
        view.activate(cx, other);
        assert!(view.pending_mouse_move.is_none());
        assert!(view.native.as_ref().unwrap().console(first).unwrap().1.iter()
            .any(|entry| entry.from_page && entry.text.as_ref() == "old page move"));
        assert!(cx.next_frame_is_pending(view.native_frame), "activate schedules the new tab's rAF");
        native_frame(view, cx);
        assert!(view.console().unwrap().2.iter()
            .any(|entry| entry.from_page && entry.text.as_ref() == "shown frame"));

        pointer_sample(view, cx, 10., 10.);
        view.activate_offset(cx, -1);
        assert!(view.pending_mouse_move.is_none());
        pointer_sample(view, cx, 11., 11.);
        view.activate_index(cx, 1);
        assert!(view.pending_mouse_move.is_none());
        pointer_sample(view, cx, 12., 12.);
        let departing = view.new_tab(cx, "about:blank", true);
        assert!(view.pending_mouse_move.is_none());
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
            assert!(view.pending_mouse_move.is_none());
            assert!(view.console().unwrap().2.iter().any(|e| e.from_page && e.text.as_ref() == marker),
                "the previous document received the move {marker}");
        }
        for command in [WebView::go_back, WebView::go_forward, WebView::stop] {
            pointer_sample(view, cx, 14., 14.);
            command(view, cx);
            assert!(view.pending_mouse_move.is_none());
        }
        view.activate(cx, first);
        view.eval_js(cx, "document.addEventListener('mousemove', () => { document.cookie = 'moved=1; Path=/' })".into());
        assert_eq!(view.native.as_ref().unwrap().cookie_count_for_host("pointer.test"), 0);
        pointer_sample(view, cx, 15., 15.);
        view.close_tab(cx, first);
        assert!(view.pending_mouse_move.is_none());
        assert_eq!(view.native.as_ref().unwrap().cookie_count_for_host("pointer.test"), 1,
            "the closing page received the move before its session ended");
        pointer_sample(view, cx, 16., 16.);
        view.shutdown_all(cx);
        assert!(view.pending_mouse_move.is_none());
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
    let [item] = app.downloads.items() else { panic!("expected exactly one download"); };
    assert_eq!(item.state, crate::downloads::DownloadState::Completed);
    assert_eq!(item.filename, "report.txt");
    assert_eq!(item.mime, "text/plain");
    assert_eq!(std::fs::read(&item.saved_path).unwrap(), b"report contents");
    assert!(app.ui.view(&cx, ids!(download_bar)).visible());
    assert!(app.ui.label(&cx, ids!(download_summary)).text().contains("report.txt"));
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
