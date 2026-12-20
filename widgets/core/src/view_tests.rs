
    fn test_cx() -> crate::PooledCx {
        crate::checkout_test_cx()
    }
    use super::*;
    use crate::makepad_draw::cx_draw::CxDraw;
    use crate::makepad_platform::studio::{RemoteMouseDown, RemoteMouseMove, RemoteMouseUp, StudioToApp};
    use crate::widget_tree::set_ui_root;
    use std::{cell::Cell, rc::Rc};

    const PANE: DVec2 = dvec2(300.0, 120.0);

    /// One draw of a widget over the whole pane. Each widget gets its own draw
    /// list, so two of them can overlap — a control over a view, the way a
    /// child sits inside its container — without either draw invalidating the
    /// other's area.
    fn frame(cx: &mut Cx, widget: &mut dyn Widget, pass: &DrawPass, draw_list: &mut DrawList2d) {
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(cx, &event);
        let mut cx2d = Cx2d::new(&mut draw);
        cx2d.begin_pass(pass, None);
        draw_list.begin_always(&mut cx2d);
        cx2d.begin_root_turtle(PANE, Layout::flow_down());
        let _ = widget.draw_walk(&mut cx2d, &mut Scope::empty(), Walk::fixed(PANE.x, PANE.y));
        cx2d.end_pass_sized_turtle();
        draw_list.end(&mut cx2d);
        cx2d.end_pass(pass);
    }

    /// What one press and its release got out of the View.
    struct Pressed {
        /// Where the key focus ended up.
        focus: Area,
        button: Area,
        view: Area,
        /// Whether the View reported the press out to the app.
        reported_down: bool,
        /// And whether it reported the release.
        reported_up: bool,
    }

    /// The View's own action out of the batch a just-handled event left
    /// pending, before `handle_actions` drains it.
    fn reported(cx: &Cx, uid: WidgetUid) -> Option<ViewAction> {
        cx.new_actions
            .find_widget_action(uid)
            .map(|action| action.cast::<ViewAction>())
    }

    fn mouse_down(at: DVec2) -> Event {
        Event::MouseDown(MouseDownEvent {
            abs: at,
            button: MouseButton::PRIMARY,
            window_id: WindowId(1, 1),
            modifiers: KeyModifiers::default(),
            handled: Cell::new(Area::Empty),
            time: 1.0,
        })
    }

    fn mouse_up(at: DVec2) -> Event {
        Event::MouseUp(MouseUpEvent {
            abs: at,
            button: MouseButton::PRIMARY,
            window_id: WindowId(1, 1),
            modifiers: KeyModifiers::default(),
            time: 2.0,
        })
    }

    /// A press in the middle of a `capture_overload` View with a Button drawn
    /// over it, and the release that follows. With `control`, the button is
    /// handed the press first — the way a container's children are handled
    /// before its own hits — and captures the mouse; the View then sees the
    /// same press through the overload and has to decide how much of it is
    /// its to take.
    ///
    /// A Button stands in for any continuously dragged control: what the rule
    /// asks is who holds the mouse, not what kind of control it is.
    fn press(control: bool) -> Pressed {
        let mut cx = test_cx();
        let mut view = cx.with_vm(View::script_new_with_default);
        let mut button = cx.with_vm(crate::button::Button::script_new_with_default);
        // The two things that make a View hit-test its own area at all.
        view.capture_overload = true;
        view.cursor = Some(MouseCursor::Default);
        let uid = view.widget_uid();

        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, PANE);
        let mut view_list = DrawList2d::new(&mut cx);
        let mut button_list = DrawList2d::new(&mut cx);
        frame(&mut cx, &mut view, &pass, &mut view_list);
        frame(&mut cx, &mut button, &pass, &mut button_list);

        let at = PANE * 0.5;
        assert!(
            view.area().is_valid(&cx) && view.area().clipped_rect(&cx).contains(at),
            "the press point is not over the view"
        );
        assert!(
            button.area().is_valid(&cx) && button.area().clipped_rect(&cx).contains(at),
            "the press point is not over the control"
        );

        cx.fingers.first_mouse_button = Some((MouseButton::PRIMARY, WindowId(1, 1)));
        let event = mouse_down(at);
        if control {
            button.handle_event(&mut cx, &event, &mut Scope::empty());
            assert!(
                cx.fingers.any_areas_captured(),
                "the control did not take the press, so this test proves nothing"
            );
        }
        view.handle_event(&mut cx, &event, &mut Scope::empty());
        let reported_down = matches!(reported(&cx, uid), Some(ViewAction::FingerDown(_)));
        // `set_key_focus` only records the request; the focus moves when the
        // cycle runs, which it does after the press's actions are dispatched.
        cx.handle_actions();
        let focus = cx.key_focus();

        // The same pointer let go. The control that held it still holds it —
        // nothing releases a digit in a test — so the release is the tail of
        // exactly the press above.
        let event = mouse_up(at);
        if control {
            button.handle_event(&mut cx, &event, &mut Scope::empty());
        }
        view.handle_event(&mut cx, &event, &mut Scope::empty());
        let reported_up = matches!(reported(&cx, uid), Some(ViewAction::FingerUp(_)));
        cx.fingers.first_mouse_button = None;
        cx.handle_actions();

        Pressed {
            focus,
            button: button.area(),
            view: view.area(),
            reported_down,
            reported_up,
        }
    }

    /// The rule, for the one press a View can be handed that is not its own: a
    /// control holding the mouse keeps the keyboard it took with that press,
    /// and the container co-capturing the same press does not pull the focus
    /// out from under it.
    #[test]
    fn a_control_holding_the_mouse_keeps_the_key_focus_it_took() {
        crate::on_test_cx(|| {
        let pressed = press(true);
        assert_eq!(
            pressed.focus, pressed.button,
            "the container took the control's key focus"
        );
        assert_ne!(
            pressed.focus, pressed.view,
            "the container took the control's key focus"
        );
        });
    }

    /// And the View is not broken while fixing it: a press nothing else holds
    /// is its own, and still moves the keyboard to it.
    #[test]
    fn a_press_nothing_else_holds_still_focuses_the_view() {
        crate::on_test_cx(|| {
        let pressed = press(false);
        assert_eq!(
            pressed.focus, pressed.view,
            "the view stopped grabbing key focus from its own press"
        );
        });
    }

    /// The focus is only one of the press-like states the rule names. A View
    /// that stood down from the press must not report it either: a
    /// `ViewAction::FingerDown` out to the app is the container claiming a
    /// press the control holding the pointer already owns.
    #[test]
    fn a_control_holding_the_mouse_keeps_the_press_from_being_reported() {
        crate::on_test_cx(|| {
        assert!(
            !press(true).reported_down,
            "the container reported a press a control was holding"
        );
        assert!(
            press(false).reported_down,
            "the view stopped reporting its own press"
        );
        });
    }

    /// And the release that ends it. A View that stood down at the press has
    /// no press to end, so an up for it would hand the app half a click out of
    /// a gesture that was never the View's.
    #[test]
    fn a_press_a_view_stood_down_from_reports_no_release() {
        crate::on_test_cx(|| {
        assert!(
            !press(true).reported_up,
            "the container reported the release of a press it never took"
        );
        assert!(
            press(false).reported_up,
            "the view stopped reporting the release of its own press"
        );
        });
    }

    /// A View that scrolls, with content four panes tall so its vertical bar
    /// has somewhere to run. Answers the View and the pass state that has to
    /// outlive it.
    fn scrolling_view(cx: &mut Cx) -> (View, DrawPass, DrawList2d) {
        let mut view = cx.with_vm(View::script_new_with_default);
        view.capture_overload = true;
        view.cursor = Some(MouseCursor::Default);
        view.scroll_bars_obj = Some(Box::new(cx.with_vm(ScrollBars::script_new_with_default)));

        let mut tall = cx.with_vm(View::script_new_with_default);
        tall.walk = Walk::fixed(PANE.x, PANE.y * 4.0);
        view.children
            .push((live_id!(tall), WidgetRef::new_with_inner(Box::new(tall))));

        let pass = DrawPass::new(cx);
        pass.set_size(cx, PANE);
        let mut draw_list = DrawList2d::new(cx);
        // Twice: the first draw is what tells the bars how tall the content is.
        for _ in 0..2 {
            frame(cx, &mut view, &pass, &mut draw_list);
        }
        (view, pass, draw_list)
    }

    /// The areas a View owns are its own and its bars': the set it hands
    /// `is_mouse_held_outside`, which is what keeps it from reading its own
    /// scroll bar as an outsider.
    #[test]
    fn a_views_own_areas_include_its_scroll_bars() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let (view, _pass, _list) = scrolling_view(&mut cx);
        let bars = view
            .scroll_bars_obj
            .as_ref()
            .expect("the view lost its scroll bars")
            .bar_areas();
        let mine = view.pointer_areas();
        assert_eq!(
            mine.as_slice(),
            &[view.area(), bars[0], bars[1]],
            "a view asked about the pointer with something other than everything it owns"
        );
        });
    }

    /// FIX 2, the one a View can hit on its own: a press on its OWN scroll bar
    /// is a press on its own furniture. The bar captures the mouse like any
    /// dragged control, and a View that named only its content area would read
    /// that as an outsider and stand down against itself — dropping the focus
    /// and the press report for a press that was its all along.
    #[test]
    fn a_view_does_not_stand_down_against_its_own_scroll_bar() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let (mut view, _pass, _list) = scrolling_view(&mut cx);
        let uid = view.widget_uid();

        let bar = view.pointer_areas()[2];
        assert!(
            bar.is_valid(&cx),
            "the view drew no vertical scroll bar, so this test proves nothing"
        );
        let rect = bar.clipped_rect(&cx);
        let at = rect.pos + rect.size * 0.5;

        // The mouse arrives first, as a real one does: an idle bar fades
        // out and lets a press through, and the pointer entering its strip
        // is what shows it.
        let arrive = Event::MouseMove(MouseMoveEvent {
            abs: at,
            lock_delta: DVec2::default(),
            window_id: WindowId(1, 1),
            modifiers: KeyModifiers::default(),
            time: 0.5,
            handled: Cell::new(Area::Empty),
        });
        view.handle_event(&mut cx, &arrive, &mut Scope::empty());
        cx.fingers.first_mouse_button = Some((MouseButton::PRIMARY, WindowId(1, 1)));
        let event = mouse_down(at);
        view.handle_event(&mut cx, &event, &mut Scope::empty());
        assert!(
            cx.fingers.is_area_captured(bar),
            "the scroll bar did not take the press, so this test proves nothing"
        );
        let reported = matches!(reported(&cx, uid), Some(ViewAction::FingerDown(_)));
        cx.handle_actions();
        let focus = cx.key_focus();
        cx.fingers.first_mouse_button = None;

        assert!(
            reported,
            "the view stood down from a press on its own scroll bar"
        );
        assert_eq!(
            focus,
            view.area(),
            "the view refused the key focus of a press on its own scroll bar"
        );
        });
    }

    /// The widget a bare `Cx`'s event handler hands every event, as an app's root, and the
    /// View actions the app heard since they were last taken.
    #[derive(Default)]
    struct Mounted(WidgetRef, Vec<ViewAction>);

    /// A bare `Cx` that hands every event to the widget in its `Mounted` global, so a test
    /// drives it the way the platform loop does: the loop's own bookkeeping around each
    /// event (the held button, the hover cycle, the frame routing) included.
    fn mounted_cx() -> Cx {
        let mut cx = Cx::new(Box::new(|cx, event| {
            if let Event::Actions(actions) = event {
                let heard = actions.iter().filter_map(|action| action.as_widget_action().map(|action| action.cast::<ViewAction>()));
                cx.global::<Mounted>().1.extend(heard);
            }
            let root = cx.global::<Mounted>().0.clone();
            root.handle_event(cx, event, &mut Scope::empty());
        }));
        cx.with_vm(crate::script_mod);
        cx
    }

    /// Counts the events of one kind that reach it.
    struct Counter {
        uid: WidgetUid,
        counts: fn(&Event) -> bool,
        seen: Rc<Cell<usize>>,
    }

    impl ScriptApply for Counter {}

    impl WidgetNode for Counter {
        fn widget_uid(&self) -> WidgetUid { self.uid }
        fn walk(&mut self, _cx: &mut Cx) -> Walk { Walk::default() }
        fn area(&self) -> Area { Area::Empty }
        fn redraw(&mut self, _cx: &mut Cx) {}
    }

    impl Widget for Counter {
        fn handle_event(&mut self, _cx: &mut Cx, event: &Event, _scope: &mut Scope) {
            if (self.counts)(event) {
                self.seen.set(self.seen.get() + 1);
            }
        }
    }

    fn counter_in(view: &mut View, counts: fn(&Event) -> bool) -> (WidgetUid, Rc<Cell<usize>>) {
        let seen = Rc::new(Cell::new(0));
        let uid = WidgetUid::new();
        let counter = Counter { uid, counts, seen: seen.clone() };
        view.children.push((live_id!(counter), WidgetRef::new_with_inner(Box::new(counter))));
        (uid, seen)
    }

    /// A frame for one widget goes down its branch alone: its sibling's branch is not walked.
    /// A frame for the app alone reaches no widget, and with a frame for every widget pending,
    /// or for a widget the tree can't place, every widget gets it, once.
    #[test]
    fn a_frame_for_one_widget_goes_down_its_branch_alone() {
        let mut cx = mounted_cx();
        let frames = |event: &Event| matches!(event, Event::NextFrame(_));
        let mut root = cx.with_vm(View::script_new_with_default);
        let branch = |cx: &mut Cx| {
            let mut view = cx.with_vm(View::script_new_with_default);
            let counter = counter_in(&mut view, frames);
            (WidgetRef::new_with_inner(Box::new(view)), counter)
        };
        let (a, (_, a_frames)) = branch(&mut cx);
        let (b, (b_counter, b_frames)) = branch(&mut cx);
        let b_view = b.widget_uid();
        root.children.push((live_id!(a), a));
        root.children.push((live_id!(b), b));
        let root = WidgetRef::new_with_inner(Box::new(root));
        set_ui_root(&mut cx, &root);
        cx.global::<Mounted>().0 = root.clone();
        assert_eq!(cx.widget_tree().root_uid(), root.widget_uid());
        assert_eq!(
            cx.widget_tree().parent_of(b_counter),
            Some(b_view),
            "the tree does not place the target, so this test proves nothing"
        );

        let beat = |cx: &mut Cx| {
            let before = (a_frames.get(), b_frames.get());
            cx.call_next_frame_event(0.0);
            (a_frames.get() - before.0, b_frames.get() - before.1)
        };
        // What setting up asked for goes out first.
        beat(&mut cx);
        cx.new_next_frame_for(b_counter.0);
        assert_eq!(beat(&mut cx), (0, 1), "a frame for one widget walked its sibling's branch");
        assert!(!cx.has_pending_next_frames(), "the target got its frame, yet it is asked for again");

        cx.new_next_frame_for(b_view.0);
        assert_eq!(beat(&mut cx), (0, 1), "a frame for a container reaches everything inside it alone");

        cx.new_next_frame();
        cx.new_next_frame_for(b_counter.0);
        assert_eq!(beat(&mut cx), (1, 1), "with a frame for every widget pending, every widget gets it");

        cx.new_next_frame_app();
        assert_eq!(beat(&mut cx), (0, 0), "a frame for the app alone reached a widget");
        assert!(!cx.has_pending_next_frames());

        cx.new_next_frame_for(WidgetUid::new().0);
        assert_eq!(beat(&mut cx), (1, 1), "a frame for a widget the tree can't place must go to every widget");
        assert!(!cx.has_pending_next_frames(), "every widget got it, so it is not sent again");
    }

    /// A View with a cursor over the whole pane, mounted, and a counter of the mouse moves its
    /// children get. Answers the counter and the pass state that has to outlive it.
    fn mounted_view(cx: &mut Cx, clipped: bool) -> (Rc<Cell<usize>>, DrawPass, DrawList2d) {
        let mut view = cx.with_vm(View::script_new_with_default);
        view.cursor = Some(MouseCursor::Default);
        view.layout.clip_x = clipped;
        let (_, moves) = counter_in(&mut view, |event| matches!(event, Event::MouseMove(_)));
        let pass = DrawPass::new(cx);
        pass.set_size(cx, PANE);
        let mut draw_list = DrawList2d::new(cx);
        frame(cx, &mut view, &pass, &mut draw_list);
        assert!(view.area().is_valid(cx), "the view drew nothing, so this test proves nothing");
        cx.global::<Mounted>().0 = WidgetRef::new_with_inner(Box::new(view));
        (moves, pass, draw_list)
    }

    /// Inside the pane, and two points right of it (another panel).
    const INSIDE: DVec2 = dvec2(150.0, 60.0);
    const OUTSIDE: DVec2 = dvec2(340.0, 60.0);
    const FAR_OUTSIDE: DVec2 = dvec2(380.0, 60.0);

    /// One mouse message through the loop, and the View actions the app heard from it.
    fn mouse(cx: &mut Cx, msg: StudioToApp) -> Vec<ViewAction> {
        cx.dispatch_studio_msg(msg, WindowId(1, 1), DVec2::default());
        std::mem::take(&mut cx.global::<Mounted>().1)
    }

    fn move_to(at: DVec2, time: f64) -> StudioToApp {
        StudioToApp::MouseMove(RemoteMouseMove { x: at.x, y: at.y, time, ..Default::default() })
    }

    fn press_at(at: DVec2, time: f64) -> StudioToApp {
        StudioToApp::MouseDown(RemoteMouseDown { x: at.x, y: at.y, time, button_raw_bits: MouseButton::PRIMARY.bits(), ..Default::default() })
    }

    fn release_at(at: DVec2, time: f64) -> StudioToApp {
        StudioToApp::MouseUp(RemoteMouseUp { x: at.x, y: at.y, time, button_raw_bits: MouseButton::PRIMARY.bits(), ..Default::default() })
    }

    fn hover_outs(actions: &[ViewAction]) -> usize {
        actions.iter().filter(|action| matches!(action, ViewAction::FingerHoverOut(_))).count()
    }

    /// A mouse move that passes a clipped View by does not walk its children: neither while
    /// nothing is held nor while a press another widget took holds the button. The move that
    /// leaves still goes in, so the View and its children hover out, once.
    #[test]
    fn a_move_that_passes_a_clipped_view_by_does_not_reach_its_children() {
        let mut cx = mounted_cx();
        let (moves, _pass, _list) = mounted_view(&mut cx, true);
        let mut outs = 0;
        outs += hover_outs(&mouse(&mut cx, move_to(INSIDE, 1.0)));
        assert_eq!(moves.get(), 1);
        outs += hover_outs(&mouse(&mut cx, move_to(OUTSIDE, 2.0)));
        assert_eq!(moves.get(), 2, "the move that leaves must reach the children, for their hover-outs");
        outs += hover_outs(&mouse(&mut cx, move_to(FAR_OUTSIDE, 3.0)));
        assert_eq!(moves.get(), 2, "a move that passes the view by walked its children");

        // Another panel's control takes the press and drags across that panel.
        outs += hover_outs(&mouse(&mut cx, press_at(OUTSIDE, 4.0)));
        outs += hover_outs(&mouse(&mut cx, move_to(FAR_OUTSIDE, 4.1)));
        outs += hover_outs(&mouse(&mut cx, move_to(OUTSIDE, 4.2)));
        assert_eq!(moves.get(), 2, "another widget's drag walked this view's children");
        outs += hover_outs(&mouse(&mut cx, release_at(OUTSIDE, 4.3)));
        assert_eq!(outs, 1, "leaving the view must hover it out exactly once");
    }

    /// A drag that starts in a clipped View keeps its moves when it leaves, and the moves after
    /// the release pass the View by again.
    #[test]
    fn a_drag_that_starts_in_a_clipped_view_keeps_its_moves_outside() {
        let mut cx = mounted_cx();
        let (moves, _pass, _list) = mounted_view(&mut cx, true);
        mouse(&mut cx, move_to(INSIDE, 1.0));
        mouse(&mut cx, press_at(INSIDE, 2.0));
        for (n, at) in [OUTSIDE, FAR_OUTSIDE].into_iter().enumerate() {
            let actions = mouse(&mut cx, move_to(at, 2.1 + n as f64 * 0.1));
            assert_eq!(moves.get(), 2 + n, "a drag out of the view lost its moves");
            assert!(
                actions.iter().any(|action| matches!(action, ViewAction::FingerMove(_))),
                "the view lost the drag it took"
            );
        }
        mouse(&mut cx, release_at(FAR_OUTSIDE, 2.5));
        let held = moves.get();
        mouse(&mut cx, move_to(OUTSIDE, 3.0));
        assert_eq!(moves.get(), held, "after the release a move outside walked the children again");
    }

    /// An unclipped View can show children outside itself, and an open popover (it holds the
    /// sweep lock) can draw outside its owner: they get every move.
    #[test]
    fn an_unclipped_view_or_an_open_popover_gets_every_move() {
        let mut cx = mounted_cx();
        let (moves, _pass, _list) = mounted_view(&mut cx, false);
        for (n, at) in [INSIDE, OUTSIDE, FAR_OUTSIDE, OUTSIDE].into_iter().enumerate() {
            mouse(&mut cx, move_to(at, 1.0 + n as f64));
        }
        assert_eq!(moves.get(), 4, "an unclipped view lost a move");

        let mut cx = mounted_cx();
        let (moves, _pass, _list) = mounted_view(&mut cx, true);
        mouse(&mut cx, move_to(OUTSIDE, 1.0));
        mouse(&mut cx, move_to(FAR_OUTSIDE, 2.0));
        let culled = moves.get();
        let popover = cx.global::<Mounted>().0.area();
        cx.sweep_lock(popover);
        mouse(&mut cx, move_to(OUTSIDE, 3.0));
        assert_eq!(moves.get(), culled + 1, "a view under an open popover lost a move");
        cx.sweep_unlock(popover);
    }
