    use super::*;
    use crate::button::ButtonAction;
    use crate::makepad_draw::cx_draw::CxDraw;
    use std::cell::Cell;

    const SIZE: DVec2 = DVec2 { x: 800.0, y: 600.0 };

    struct Target {
        pass: DrawPass,
        draw_list: DrawList2d,
        overlay: Overlay,
    }

    impl Target {
        fn new(cx: &mut Cx) -> Self {
            let overlay = cx.with_vm(|vm| Overlay::script_new(vm));
            Target { pass: DrawPass::new(cx), draw_list: DrawList2d::new(cx), overlay }
        }

        fn draw(&mut self, cx: &mut Cx, root: &WidgetRef) {
            self.pass.set_size(cx, SIZE);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&self.pass, None);
            self.draw_list.begin_always(&mut cx2d);
            self.overlay.begin(&mut cx2d);
            cx2d.begin_root_turtle(SIZE, Layout::flow_down());
            root.draw_all(&mut cx2d, &mut Scope::empty());
            cx2d.end_pass_sized_turtle();
            self.overlay.end(&mut cx2d);
            self.draw_list.end(&mut cx2d);
            cx2d.end_pass(&self.pass);
        }
    }

    fn press(abs: DVec2) -> Event {
        Event::MouseDown(MouseDownEvent {
            abs,
            button: MouseButton::PRIMARY,
            window_id: WindowId(1, 1),
            modifiers: KeyModifiers::default(),
            handled: Cell::new(Area::Empty),
            time: 0.0,
        })
    }

    fn release(abs: DVec2) -> Event {
        Event::MouseUp(MouseUpEvent {
            abs,
            button: MouseButton::PRIMARY,
            window_id: WindowId(1, 1),
            modifiers: KeyModifiers::default(),
            time: 0.0,
        })
    }

    /// A press and its release through the whole page, in tree order, and
    /// whether the button heard the press.
    fn click(cx: &mut Cx, root: &WidgetRef, at: DVec2, button: &WidgetRef) -> bool {
        let mut heard = false;
        for event in [press(at), release(at)] {
            let actions = cx.capture_actions(|cx| root.handle_event(cx, &event, &mut Scope::empty()));
            heard |= actions
                .iter()
                .filter_map(|action| action.as_widget_action())
                .any(|action| {
                    action.widget_uid == button.widget_uid()
                        && matches!(action.cast::<ButtonAction>(), ButtonAction::Pressed(_))
                });
        }
        heard
    }

    fn middle(cx: &Cx, widget: &WidgetRef) -> DVec2 {
        let rect = widget.area().rect(cx);
        assert!(rect.size.x > 0.0, "not drawn");
        rect.pos + rect.size * 0.5
    }

    #[test]
    fn drop_down_popup_stale_row_press_is_refused() {
        use a11y_tree::{ActionArg, ActionRequest, ActionResult, Actions as A, NodeId};
        use makepad_platform::a11y::{semantic_rect, snapshot_rect};

        // Send the request through platform dispatch so a fallback click, or a
        // Select from either dropdown, is visible to the test.
        let mut cx = Cx::new(Box::new(|cx, event| {
            if let Event::Actions(actions) = event {
                let picks = cx.global::<Vec<(WidgetUid, usize)>>();
                for action in actions.iter().filter_map(|a| a.as_widget_action()) {
                    if let Some(DropDownAction::Select(index)) = action.action.downcast_ref() {
                        picks.push((action.widget_uid, *index));
                    }
                }
            }
            if let Some(root) = cx.get_global_ref::<WidgetRef>().cloned() {
                root.handle_event(cx, event, &mut Scope::empty());
            }
        }));
        cx.init_cx_os();
        cx.with_vm(crate::script_mod);
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    flow: Down
                    pick := DropDown{labels: ["First" "Old"]}
                    other := DropDown{labels: ["Left" "Right"]}
                }
            });
            WidgetRef::script_from_value(vm, value)
        });
        cx.set_global(root.clone());
        let window = WindowHandle::new(&mut cx);
        let window_id = window.window_id();
        let window_uid = WidgetUid::new();
        let mut target = Target::new(&mut cx);
        cx.a11y.set_consumers(a11y_tree::consumer::TEST);
        let mut draw = |cx: &mut Cx| {
            cx.a11y.begin_frame();
            let token = cx.a11y.begin_node(window_uid.0, None);
            cx.a11y.begin_window(window_id);
            target.draw(cx, &root);
            cx.a11y.end_window();
            cx.a11y.end_node(token, a11y_tree::Node { role: a11y_tree::Role::Window, ..Default::default() }, Area::Empty);
            let mut a11y = std::mem::take(&mut cx.a11y);
            a11y.finish_frame(Area::Empty, |_| None, |area| snapshot_rect(&area, cx).map(semantic_rect),
                |_| None, |_, _| {});
            cx.a11y = a11y;
        };
        let act = |cx: &mut Cx, node, action| {
            cx.dispatch_a11y_action(window_id, ActionRequest { req: 1, node, action, arg: ActionArg::None });
            let result = cx.take_platform_ops().into_iter().find_map(|op| match op {
                CxOsOp::A11yActionDone { req: 1, result, .. } => Some(ActionResult::from_u8(result)),
                _ => None,
            }).expect("the accessibility request completed");
            (result, std::mem::take(cx.global::<Vec<(WidgetUid, usize)>>()))
        };
        draw(&mut cx);
        let pick = root.drop_down(&cx, ids!(pick));
        let other = root.drop_down(&cx, ids!(other));
        assert!(pick.borrow().unwrap().popup_menu_key() == other.borrow().unwrap().popup_menu_key());
        // Give the second dropdown its own valid label snapshot before the first claims the menu.
        other.borrow_mut().unwrap().set_active(&mut cx);
        draw(&mut cx);
        other.borrow_mut().unwrap().set_closed(&mut cx);
        pick.borrow_mut().unwrap().set_active(&mut cx);
        draw(&mut cx);
        let row = |index| {
            let mut node = None;
            pick.children(&mut |id, item| {
                if id == LiveId(index) { node = Some(NodeId::widget(item.widget_uid().0)); }
            });
            node.expect("the open popup drew the row")
        };
        let first = row(0);
        let old = row(1);
        pick.set_labels(&mut cx, vec!["First".into(), "New".into()]);
        assert_eq!(act(&mut cx, old, A::PRESS), (ActionResult::Unsupported, vec![]));
        assert_eq!(act(&mut cx, old, A::SELECT), (ActionResult::Unsupported, vec![]));
        assert_eq!(pick.borrow().unwrap().keyed_item, None);

        draw(&mut cx);
        assert_eq!(row(1), old, "redrawing rebinds the same row UID");
        // Disable a row after publication so the request reaches the dropdown.
        pick.set_disabled_items(&mut cx, vec![true, false]);
        assert_eq!(act(&mut cx, first, A::PRESS), (ActionResult::Disabled, vec![]));
        assert_eq!(act(&mut cx, old, A::SELECT), (ActionResult::Handled, vec![]));
        assert_eq!(pick.borrow().unwrap().keyed_item, Some(1));
        assert_eq!(pick.selected_item(), 0, "highlighting preserves the choice");
        assert_eq!(act(&mut cx, old, A::TOGGLE), (ActionResult::Unsupported, vec![]));
        assert_eq!(act(&mut cx, old, A::PRESS), (ActionResult::Handled, vec![(pick.widget_uid(), 1)]));
        assert_eq!(pick.selected_label(), "New");
        assert!(!pick.borrow().unwrap().is_active);

        other.borrow_mut().unwrap().set_active(&mut cx);
        assert!(!other.borrow().unwrap().owns_the_menu(&mut cx));
        assert!(act(&mut cx, old, A::PRESS).1.is_empty(), "neither dropdown may choose the old owner's row");
    }

    /// An open list closes on a press
    /// outside it, and the press goes no further: a button walked after the
    /// list does not hear it, though the list's lock is gone by the time
    /// the button is walked. The next press reaches the button.
    ///
    /// The list has a button of its own, and opens from Rust: with no
    /// event loop here to end a capture on release, a widget that once took
    /// a press would take every later one.
    #[test]
    fn a_press_outside_an_open_list_closes_it_and_reaches_nothing_after_it() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        cx.with_vm(crate::script_mod);
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    flow: Down
                    spacing: 20.
                    // The lists before the buttons, as a page is walked
                    // before the side panel beside it.
                    event_order: EventOrder.Down
                    pick := DropDown{width: 150.}
                    after_pick := Button{width: 150. height: 40. margin: Inset{top: 200.} text: "after"}
                }
            });
            WidgetRef::script_from_value(vm, value)
        });
        let labels = || vec!["One".to_string(), "Two".to_string(), "Three".to_string()];
        root.drop_down(&cx, ids!(pick)).set_labels(&mut cx, labels());
        let mut target = Target::new(&mut cx);
        target.draw(&mut cx, &root);
        let pick = root.widget(&cx, ids!(pick));
        let is_active = |pick: &WidgetRef| pick.borrow::<DropDown>().unwrap().is_active;

        let after = root.widget(&cx, ids!(after_pick));
        let on_after = middle(&cx, &after);
        pick.borrow_mut::<DropDown>().unwrap().set_active(&mut cx);
        target.draw(&mut cx, &root);
        assert!(is_active(&pick));
        assert!(!click(&mut cx, &root, on_after, &after), "the button heard the press that closed the drop-down's list");
        assert!(!is_active(&pick), "the press outside closed the drop-down's list");
        assert_eq!(cx.sweep_lock_area(), None);
        target.draw(&mut cx, &root);
        assert!(click(&mut cx, &root, on_after, &after), "with the list closed the button hears its press");
    }
