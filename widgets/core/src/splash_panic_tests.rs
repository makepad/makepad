    use super::*;
    use makepad_platform::event::{ScrollEvent, ScrollPhase};
    use crate::widget_async::current_splash_vm_id;

    #[derive(Default)]
    struct ObservedDispatch {
        scroll_depth: Option<[u32; 2]>,
        event_grants: Option<HostGrants>,
        draw_grants: Option<HostGrants>,
    }

    #[derive(Script, ScriptHook, Widget)]
    struct PanicChild {
        #[uid] uid: WidgetUid,
        #[source] source: ScriptObjectRef,
        #[walk] walk: Walk,
        #[redraw] #[rust] area: Area,
        #[rust] on_event: bool,
        #[rust] yielded: bool,
    }

    impl Widget for PanicChild {
        fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
            if self.on_event && matches!(event, Event::Scroll(_)) {
                cx.global::<ObservedDispatch>().scroll_depth = Some(cx.scroll_container_depth());
                cx.global::<ObservedDispatch>().event_grants = Some(cx.script_data.std.grants());
                cx.capture_actions(|_| panic!("child event"));
            }
        }

        fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
            if self.on_event {
                cx.walk_turtle_with_area(&mut self.area, walk);
                return DrawStep::done();
            }
            if self.yielded {
                cx.global::<ObservedDispatch>().draw_grants = Some(cx.script_data.std.grants());
                cx.add_begin_scroll();
                cx.sploded_scene = Some(cx.current_pass_id());
                cx.push_clip_rect(Rect::default());
                panic!("child draw");
            }
            self.yielded = true;
            cx.begin_turtle(walk, Layout::default());
            DrawStep::make_step()
        }
    }

    #[test]
    fn a_panicking_child_stops_only_its_splash() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let new_splash = |cx: &mut Cx, grants, body: &str| {
            let mut splash = cx.with_vm(|vm| Splash::script_new_with_default(vm));
            if let Some(grants) = grants {
                splash.set_grants(grants);
            }
            splash.set_text(cx, body);
            assert!(splash.last_errors.is_empty(), "the test body must load: {:?}", splash.last_errors);
            splash
        };
        let mut on_event = new_splash(&mut cx, None, r#"
            flow: Down
            scroll_bars: mod.widgets.ScrollBars{show_scroll_x: false show_scroll_y: true}
            spacer := View{width: 20 height: 160}
        "#);
        let mut on_draw = new_splash(&mut cx, Some(HostGrants::CLIPBOARD), "body := View{}");
        let mut sibling = new_splash(&mut cx, None, r#"body := Label{text: "host sibling"}"#);
        let sibling_node = a11y_tree::NodeId::widget(sibling.view.children[0].1.widget_uid().0);
        for (splash, fail_event) in [(&mut on_event, true), (&mut on_draw, false)] {
            let child = cx.with_script_vm_id(splash.vm_id, |vm| {
                let mut child = PanicChild::script_new(vm);
                child.on_event = fail_event;
                child.walk = Walk::fixed(20., 20.);
                WidgetRef::new_with_inner(Box::new(child))
            });
            splash.view.children.push((id!(probe), child));
        }

        let main = cx.with_vm(|vm| vm.heap_key());
        let (event_id, draw_id) = (on_event.vm_id, on_draw.vm_id);
        let mut scope = Scope::empty();
        let window = WindowId(0, 1);
        let parent = WidgetUid::new();
        cx.a11y.on = true;
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(120., 120.));
        let mut list = DrawList2d::new(&mut cx);
        let mut stop_labels = Vec::new();
        for frame in 0..2 {
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut cx, &event);
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_pass(&pass, None);
            list.begin_always(&mut cx);
            cx.begin_root_turtle(dvec2(120., 120.), Layout::flow_down());
            cx.a11y.begin_frame();
            let token = cx.a11y.begin_node(parent.0, Some(list.id()));
            cx.a11y.begin_window(window);
            let mark = cx.unwind_mark();
            let walk = Walk::fixed(120., 40.);
            if frame == 0 {
                assert!(on_draw.draw_walk(&mut cx, &mut scope, walk).is_step(), "a healthy step reaches the host");
            }
            on_draw.draw_walk_all(&mut cx, &mut scope, walk);
            on_event.draw_walk_all(&mut cx, &mut scope, walk);
            sibling.draw_walk_all(&mut cx, &mut scope, walk);
            assert!(mark.is_balanced_with(&cx.unwind_mark()), "frame {frame} kept the host draw stacks");
            let area = sibling.area();
            cx.add_nav_stop(area, NavRole::TextInput, Inset::default());
            let (_, scroll_path) = CxDraw::iterate_nav_stops(&mut cx, list.id(), |_, stop| {
                (stop.area == area).then_some(area)
            }).expect("the sibling's navigation stop is reachable");
            assert_eq!(scroll_path, [area], "keyboard navigation reaches the sibling outside the failed scroller");
            assert!(cx.a11y.is_current_node(parent.0), "the sibling returned to the host accessibility parent");
            cx.a11y.end_window();
            cx.a11y.end_node(token, a11y_tree::Node {
                role: a11y_tree::Role::Window, ..Default::default()
            }, Area::Empty);
            cx.end_pass_sized_turtle();
            list.end(&mut cx);
            cx.end_pass(&pass);
            assert_eq!(sibling.area().rect(&cx).pos.y, 80., "both stopped boxes and the sibling occupied their slots");
            let mut host_children = None;
            cx.a11y.finish_frame(Area::Empty, |_| Some(1), |_| None, |_| None, |_, bytes| {
                let update = a11y_tree::wire::decode_update(&bytes).expect("valid semantic update");
                if let Some(root) = update.nodes.iter().find(|node| node.id == update.root) {
                    host_children = Some(root.children.clone());
                }
            });
            if frame == 0 {
                assert!(host_children.expect("the accessibility window was published").contains(&sibling_node),
                    "the next sibling was published under the host accessibility parent");
                cx.begin_scroll_container([true, true]);
                let depth = cx.scroll_container_depth();
                cx.action(id!(host_action));
                let actions = cx.new_actions.len();
                on_event.handle_event(&mut cx, &Event::Scroll(ScrollEvent {
                    window_id: window,
                    scroll: dvec2(0., 6.),
                    abs: dvec2(5., 45.),
                    modifiers: Default::default(),
                    handled_x: Default::default(),
                    handled_y: Default::default(),
                    is_mouse: true,
                    time: 0.,
                    phase: ScrollPhase::None,
                }), &mut scope);
                assert_eq!(cx.global::<ObservedDispatch>().event_grants, Some(HostGrants::NONE),
                    "the default Splash dispatched its event without host grants");
                assert_eq!(cx.global::<ObservedDispatch>().draw_grants, Some(HostGrants::CLIPBOARD),
                    "the resumed draw ran with the granted Splash's capabilities");
                assert_eq!(cx.global::<ObservedDispatch>().scroll_depth, Some([depth[0], depth[1] + 1]),
                    "the scrolling View opened its vertical event scope before the child panicked");
                assert_eq!(cx.scroll_container_depth(), depth, "the host kept its enclosing scroll scopes");
                cx.end_scroll_container([true, true]);
                assert_eq!(cx.new_actions.len(), actions, "the host kept its pending actions");
                assert!(!crate::widget_async::splash_vm_is_live(&mut cx, event_id), "the event stopped its isolate");
            }
            assert_eq!(current_splash_vm_id(&mut cx), MAIN_SPLASH_VM_ID, "dispatch returned to the host VM");
            assert_eq!(cx.with_vm(|vm| vm.heap_key()), main, "the host VM survived");
            assert!(!crate::widget_async::splash_vm_is_live(&mut cx, draw_id), "the draw stopped its isolate");
            for (i, stopped) in [&mut on_draw, &mut on_event].into_iter().enumerate() {
                stopped.handle_event(&mut cx, &Event::Signal, &mut scope);
                assert_eq!(stopped.last_errors, ["this app stopped"], "each box reports one stop");
                let label = &stopped.view.children[0].1;
                assert_eq!(label.text(), "this app stopped", "the stopped box shows its error");
                if frame == 0 {
                    stop_labels.push(label.widget_uid());
                } else {
                    assert_eq!(label.widget_uid(), stop_labels[i], "the stop was handled once");
                }
            }
        }
        on_draw.set_text(&mut cx, "");
        assert!(on_draw.view.children.is_empty(), "clearing a stopped body clears the message");
        sibling.stop(&mut cx);
    }
