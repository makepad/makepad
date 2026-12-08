//! The native engine's news for the chrome.
#![forbid(unsafe_code)]

use super::*;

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
