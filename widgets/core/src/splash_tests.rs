    use super::*;
    use crate::makepad_draw::text::selection::{Cursor, Selection};
    use crate::makepad_platform::event::TextClipboardEvent;
    use crate::makepad_platform::studio::{RemoteMouseDown, RemoteMouseUp, StudioToApp};
    use crate::text_input::TextInput;
    use crate::widget_async::with_isolate;

    fn mount(cx: &mut Cx, grants: Option<HostGrants>, body: &str) -> Splash {
        let mut splash = cx.with_vm(Splash::script_new_with_default);
        if let Some(grants) = grants {
            splash.set_grants(grants);
        }
        splash.set_text(cx, body);
        assert!(splash.last_errors.is_empty(), "guest body must load: {:?}", splash.last_errors);
        splash
    }

    #[test]
    fn default_splash_blocks_link_label_copy_button_and_text_clipboard_while_granted_allows_them() {
        const URL: &str = "https://example.invalid/";
        const BODY: &str = r#"
            flow: Down
            link := LinkLabel{ width: 80 height: 30 text: "go" url: "https://example.invalid/" }
            copy := Button{ width: 80 height: 30 text: "copy" text_to_copy: "secret" }
            input := TextInput{ width: 100 height: 30 text: "hello world" }
        "#;

        #[derive(Default)]
        struct Mounted(WidgetRef);
        let mut cx = Cx::new(Box::new(|cx, event| {
            let root = cx.global::<Mounted>().0.clone();
            root.handle_event(cx, event, &mut Scope::empty());
        }));
        cx.with_vm(crate::script_mod);
        let window = WindowHandle::new(&mut cx);
        let pass = DrawPass::new(&mut cx);
        let size = dvec2(120., 100.);
        pass.set_size(&mut cx, size);
        let mut list = DrawList2d::new(&mut cx);

        for grants in [None, Some(HostGrants::OPEN_URL.union(HostGrants::CLIPBOARD))] {
            let splash = mount(&mut cx, grants, BODY);
            let root = WidgetRef::new_with_inner(Box::new(splash));
            cx.global::<Mounted>().0 = root.clone();
            {
                let event = DrawEvent::default();
                let mut draw = CxDraw::new(&mut cx, &event);
                let mut cx = Cx2d::new(&mut draw);
                cx.begin_pass(&pass, None);
                list.begin_always(&mut cx);
                cx.begin_root_turtle(size, Layout::flow_down());
                root.draw_walk_all(&mut cx, &mut Scope::empty(), Walk::fixed(size.x, size.y));
                cx.end_pass_sized_turtle();
                list.end(&mut cx);
                cx.end_pass(&pass);
            }

            let click = |cx: &mut Cx, child: &WidgetRef| {
                let area = child.area();
                let rect = area.clipped_rect(cx);
                assert!(area.is_valid(cx) && rect.size.x > 0. && rect.size.y > 0., "click target must be drawn");
                let at = rect.center();
                for msg in [
                    StudioToApp::MouseDown(RemoteMouseDown { x: at.x, y: at.y, button_raw_bits: 1, time: 1., ..Default::default() }),
                    StudioToApp::MouseUp(RemoteMouseUp { x: at.x, y: at.y, button_raw_bits: 1, time: 1.1, ..Default::default() }),
                ] {
                    cx.dispatch_studio_msg(msg, window.window_id(), dvec2(0., 0.));
                }
            };
            let link = root.child(id!(link));
            let copy = root.child(id!(copy));
            let input = root.child(id!(input));
            let _ = cx.take_platform_ops();
            click(&mut cx, &link);
            let urls: Vec<_> = cx.take_platform_ops().into_iter().filter_map(|op| match op {
                CxOsOp::OpenUrl { url, in_place } => Some((url, in_place)),
                _ => None,
            }).collect();
            assert_eq!(urls, grants.map(|_| (URL.to_owned(), OpenUrlInPlace::No)).into_iter().collect::<Vec<_>>(),
                "link click opens its exact URL only with OPEN_URL");

            let copies = |cx: &mut Cx| cx.take_platform_ops().into_iter().filter_map(|op| match op {
                CxOsOp::CopyToClipboard(write) => Some(write.text),
                _ => None,
            }).collect::<Vec<_>>();
            let expected = grants.map(|_| "secret".to_owned()).into_iter().collect::<Vec<_>>();
            click(&mut cx, &copy);
            assert_eq!(copies(&mut cx), expected, "pointer press copies exactly once only with CLIPBOARD");
            root.handle_event(&mut cx, &Event::A11yAction(a11y_tree::ActionRequest {
                req: 1, node: a11y_tree::NodeId::widget(copy.widget_uid().0),
                action: a11y_tree::Actions::PRESS, arg: a11y_tree::ActionArg::None,
            }), &mut Scope::empty());
            assert_eq!(copies(&mut cx), expected, "accessibility press copies exactly once only with CLIPBOARD");

            {
                let mut field = input.borrow_mut::<TextInput>().expect("input is a TextInput");
                field.take_key_focus(&mut cx);
                field.set_selection(&mut cx, Selection { anchor: Cursor::default(), cursor: Cursor { index: 5, ..Default::default() } });
            }
            cx.handle_actions(); // Deliver the queued button action and commit the field's focus.
            assert!(cx.has_key_focus(input.area()), "clipboard events must reach the focused field");
            let selected = grants.map(|_| "hello".to_owned());
            let copy_event = TextClipboardEvent::default();
            root.handle_event(&mut cx, &Event::TextCopy(copy_event.clone()), &mut Scope::empty());
            assert_eq!(copy_event.written().map(|w| w.text), selected, "copy returns the selection only with CLIPBOARD");
            assert_eq!(input.text(), "hello world", "copy preserves the selection's text");
            let cut_event = TextClipboardEvent::default();
            root.handle_event(&mut cx, &Event::TextCut(cut_event.clone()), &mut Scope::empty());
            assert_eq!(cut_event.written().map(|w| w.text), selected, "cut returns the selection only with CLIPBOARD");
            assert_eq!(input.text(), if grants.is_some() { " world" } else { "hello world" },
                "only a granted cut removes the selection");
            root.borrow_mut::<Splash>().unwrap().stop(&mut cx);
        }
    }

    #[test]
    fn nested_splash_cannot_escalate_allow_net_or_desktop_grants() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let mut outer = mount(&mut cx, None, "online := Splash{ allow_net: true }\ndesktop := Splash{}");
        let outer_id = outer.vm_id;
        assert_eq!(outer.granted, HostGrants::NONE, "outer Splash must have default grants");
        with_isolate(&mut cx, outer_id, |cx| {
            for (name, widget) in &outer.view.children {
                let mut inner = widget.borrow_mut::<Splash>().expect("nested Splash");
                if *name == id!(desktop) {
                    inner.set_grants(HostGrants::DESKTOP_ALL);
                } else {
                    assert!(inner.allow_net, "the nested DSL must request NETWORK");
                }
                inner.set_text(cx, r#"lbl := Label{ text: "hi" }"#);
                assert!(inner.last_errors.is_empty(), "nested body must load: {:?}", inner.last_errors);
                assert_ne!(inner.vm_id, MAIN_SPLASH_VM_ID, "nested Splash allocated an isolate");
                assert_ne!(inner.vm_id, outer_id, "nested Splash has its own isolate");
                assert_eq!(inner.granted, HostGrants::NONE, "parent restricts the nested grant request");
                cx.with_script_vm_id(inner.vm_id, |vm| {
                    assert_eq!(vm.cx().script_data.std.grants(), HostGrants::NONE, "nested VM has no persistent grants");
                    assert!(vm.cx().script_data.std.net.is_none(), "nested VM has no network runtime");
                });
                inner.stop(cx);
            }
        });
        assert_eq!(outer.view.children.len(), 2, "both nested requests were exercised");
        outer.stop(&mut cx);
    }

    #[test]
    fn splash_set_grants_none_overrides_dsl_allow_net() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let mut splash = cx.with_vm(Splash::script_new_with_default);
        splash.set_allow_net(true);
        splash.set_grants(HostGrants::NONE);
        splash.set_text(&mut cx, "lbl := Label{}");
        assert!(splash.last_errors.is_empty(), "offline body must load");
        assert_ne!(splash.vm_id, MAIN_SPLASH_VM_ID, "the host override was applied to an allocated isolate");
        assert_eq!(splash.granted, HostGrants::NONE, "the override wins over allow_net");
        cx.with_script_vm_id(splash.vm_id, |vm| {
            assert_eq!(vm.cx().script_data.std.grants(), HostGrants::NONE, "guest sees the override");
            assert!(vm.cx().script_data.std.net.is_none(), "offline VM has no network runtime");
            vm.capture_errors();
            let result = vm.eval(makepad_script::script! {
                mod.net.http_request(mod.net.HttpRequest{url: "about:blank"}, mod.net.HttpEvents{})
            });
            let errors = vm.take_errors();
            assert!(result.is_err() && errors.iter().any(|e| e.contains("host request")),
                "guest HTTP calls must be denied by the grant: {errors:?}");
            for read in [
                makepad_script::script! { mod.theme.font_label.font_family[0].res.path },
                makepad_script::script! { mod.theme.font_label.font_family[0].res.data },
            ] {
                vm.capture_errors();
                let result = vm.eval(read);
                let errors = vm.take_errors();
                assert!(result.is_err() && errors.iter().any(|e| e.contains("local resource access")),
                    "an offline guest cannot read a theme resource's path or bytes: {result:?} {errors:?}");
            }
        });
        let path = cx.with_vm(|vm| {
            let path = vm.eval(makepad_script::script! { mod.theme.font_label.font_family[0].res.path });
            vm.string_with(path, |_, s| s.to_owned()).unwrap_or_default()
        });
        assert!(path.ends_with("IBMPlexSans-Text.ttf"), "the host still reads its own resource's path: {path:?}");
        splash.stop(&mut cx);
    }
