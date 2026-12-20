    use super::*;
    use crate::makepad_draw::cx_draw::CxDraw;
    use crate::makepad_platform::studio::{RemoteMouseDown, RemoteMouseUp, StudioToApp};

    const PANE: DVec2 = dvec2(300.0, 120.0);

    struct TailRows {
        root: WidgetRef,
        pass: DrawPass,
        draw_list: DrawList2d,
        heights: Vec<f64>,
        pane_h: f64,
    }

    impl TailRows {
        fn new(cx: &mut Cx, heights: Vec<f64>, auto_tail: bool, emit_scroll_actions: bool, keep_end_on_resize: bool) -> Self {
            let root = cx.with_vm(|vm| {
                let value = crate::script_eval!(vm, {
                    use mod.prelude.widgets.*
                    use mod.widgets.*
                    View{
                        width: Fill height: Fill flow: Down
                        list := PortalList{
                            width: Fill height: Fill flow: Down
                            selectable: false
                            auto_tail: #(auto_tail)
                            emit_scroll_actions: #(emit_scroll_actions)
                            keep_end_on_resize: #(keep_end_on_resize)
                            Row := View{width: Fill height: 40. show_bg: true}
                        }
                    }
                });
                WidgetRef::script_from_value(vm, value)
            });
            Self { root, pass: DrawPass::new(cx), draw_list: DrawList2d::new(cx), heights, pane_h: PANE.y }
        }

        fn draw(&mut self, cx: &mut Cx) -> ActionsBuf {
            let pane = dvec2(PANE.x, self.pane_h);
            self.pass.set_size(cx, pane);
            cx.capture_actions(|cx| {
                let event = DrawEvent::default();
                let mut draw = CxDraw::new(cx, &event);
                let mut cx2d = Cx2d::new(&mut draw);
                cx2d.begin_pass(&self.pass, None);
                self.draw_list.begin_always(&mut cx2d);
                cx2d.begin_root_turtle(pane, Layout::flow_down());
                let mut scope = Scope::empty();
                while let Some(step) = self.root.draw_walk(&mut cx2d, &mut scope, Walk::fill()).step() {
                    let Some(mut list) = step.borrow_mut::<PortalList>() else { continue };
                    list.set_item_range(&mut cx2d, 0, self.heights.len());
                    while let Some(id) = list.next_visible_item(&mut cx2d) {
                        if let Some(&height) = self.heights.get(id) {
                            let item = list.item(&mut cx2d, id, id!(Row));
                            let walk = Walk::new(Size::fill(), Size::Fixed(height));
                            while item.draw_walk(&mut cx2d, &mut scope, walk).is_step() {}
                        }
                    }
                }
                cx2d.end_pass_sized_turtle();
                self.draw_list.end(&mut cx2d);
                cx2d.end_pass(&self.pass);
            })
        }

        fn wheel(&self, cx: &mut Cx, dy: f64) {
            let event = Event::Scroll(ScrollEvent {
                window_id: WindowId(1, 1),
                scroll: dvec2(0.0, dy),
                abs: PANE * 0.5,
                modifiers: KeyModifiers::default(),
                handled_x: Default::default(),
                handled_y: Default::default(),
                is_mouse: true,
                time: 0.1,
                phase: ScrollPhase::None,
            });
            self.root.handle_event(cx, &event, &mut Scope::empty());
        }

        fn click(&self, cx: &mut Cx, abs: DVec2, time: f64) {
            let window_id = WindowId(1, 1);
            let button = MouseButton::PRIMARY;
            cx.dispatch_studio_msg(StudioToApp::MouseDown(RemoteMouseDown {
                x: abs.x, y: abs.y, time, button_raw_bits: button.bits(), ..Default::default()
            }), window_id, DVec2::default());
            self.root.handle_event(cx, &Event::MouseDown(MouseDownEvent {
                abs, button, window_id, time, modifiers: Default::default(), handled: Default::default(),
            }), &mut Scope::empty());
            let time = time + 0.05;
            self.root.handle_event(cx, &Event::MouseUp(MouseUpEvent {
                abs, button, window_id, time, modifiers: Default::default(),
            }), &mut Scope::empty());
            cx.dispatch_studio_msg(StudioToApp::MouseUp(RemoteMouseUp {
                x: abs.x, y: abs.y, time, button_raw_bits: button.bits(), ..Default::default()
            }), window_id, DVec2::default());
        }

        fn touch(&self, cx: &mut Cx, uid: u64, state: TouchState, abs: DVec2, time: f64) {
            let event = super::tests::finger_of(uid, state, abs, time);
            self.root.handle_event(cx, &event, &mut Scope::empty());
            if let Event::TouchUpdate(e) = event {
                cx.fingers.process_touch_update_end(&e.touches);
            }
        }
    }

    #[test]
    fn same_frame_click_keeps_tail_follow_until_drag_moves_off_end() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let settled_tail = |cx: &mut Cx| {
                let mut rows = TailRows::new(cx, vec![40.0; 10], true, true, false);
                for _ in 0..3 {
                    rows.draw(cx);
                }
                let list = rows.root.portal_list(cx, ids!(list));
                assert!(list.is_at_end() && list.borrow().unwrap().tail_range);
                (rows, list)
            };
            let (mut rows, list) = settled_tail(&mut cx);
            let at = PANE * 0.5;
            // Mouse release and touch lift can each expand the row before any draw.
            let check_growth = |rows: &mut TailRows, cx: &mut Cx, height| {
                rows.heights[9] = height;
                let jump = rows.draw(cx);
                assert!(!list.scrolled(&jump) && !list.reached_end(&jump), "jump after press at {height}");
                let settled = rows.draw(cx);
                assert!(list.scrolled(&settled) && list.is_at_end() && !list.reached_end(&settled));
                let idle = rows.draw(cx);
                assert!(!list.scrolled(&idle) && !list.reached_end(&idle) && list.is_at_end());
            };
            rows.click(&mut cx, at, 1.0);
            check_growth(&mut rows, &mut cx, 70.0);
            rows.touch(&mut cx, 1, TouchState::Start, at, 2.0);
            rows.touch(&mut cx, 1, TouchState::Stop, at, 2.05);
            check_growth(&mut rows, &mut cx, 100.0);

            let moved = at + dvec2(0.0, 24.0);
            rows.touch(&mut cx, 2, TouchState::Start, at, 3.0);
            rows.touch(&mut cx, 2, TouchState::Move, moved, 3.05);
            rows.touch(&mut cx, 2, TouchState::Stop, moved, 3.5);
            assert!(!list.borrow().unwrap().tail_range);
            assert!(matches!(list.borrow().unwrap().scroll_state, ScrollState::Stopped));
            let away = rows.draw(&mut cx);
            assert!(list.scrolled(&away) && !list.is_at_end());
            rows.heights[9] = 130.0;
            rows.draw(&mut cx);
            assert!(!list.is_at_end(), "growth after a drag moved the reader back to the end");

            let (mut rows, list) = settled_tail(&mut cx);
            let next_frame = cx.new_next_frame();
            list.borrow_mut().unwrap().select_scroll_state = Some(SelectScrollState {
                next_frame, last_abs: dvec2(150.0, 5.0),
            });
            let event = Event::NextFrame(NextFrameEvent {
                frame: 1, time: 4.0, set: std::collections::HashSet::from([next_frame]),
            });
            rows.root.handle_event(&mut cx, &event, &mut Scope::empty());
            list.borrow_mut().unwrap().select_scroll_state = None;
            assert!(!list.borrow().unwrap().tail_range, "selection scrolled away");
            let away = rows.draw(&mut cx);
            assert!(list.scrolled(&away) && !list.is_at_end());

            let (mut rows, list) = settled_tail(&mut cx);
            list.set_tail_range(false);
            rows.click(&mut cx, at, 5.0);
            rows.heights[9] = 70.0;
            let detached = rows.draw(&mut cx);
            assert!(list.scrolled(&detached) && !list.is_at_end() && !list.borrow().unwrap().tail_range);
            list.set_tail_range(true);
            rows.draw(&mut cx);
            rows.draw(&mut cx);
            list.borrow_mut().unwrap().scroll_state = ScrollState::Tailing {
                next_frame: cx.new_next_frame(), velocity: 10.0,
            };
            rows.touch(&mut cx, 3, TouchState::Start, at, 6.0);
            assert!(!list.borrow().unwrap().tail_range && list.borrow().unwrap().detect_tail_in_draw);
            rows.touch(&mut cx, 3, TouchState::Stop, at, 6.05);
        });
    }

    #[test]
    fn tail_row_growth_notifies_settled_at_end_without_spurious_reached_end() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let mut rows = TailRows::new(&mut cx, vec![40.0; 10], true, true, false);
            let list = rows.root.portal_list(&cx, ids!(list));
            rows.draw(&mut cx);
            rows.draw(&mut cx);
            let idle = rows.draw(&mut cx);
            assert_eq!((list.first_id(), list.scroll_position()), (7, 0.0));
            assert!(list.is_at_end() && !list.scrolled(&idle) && !list.reached_end(&idle));

            // A small change within a row and a change larger than the viewport.
            for height in [70.0, 200.0] {
                rows.heights[9] = height;
                let jump = rows.draw(&mut cx);
                assert!(!list.scrolled(&jump) && !list.reached_end(&jump), "tail jump at {height}");
                let settled = rows.draw(&mut cx);
                assert!(list.scrolled(&settled) && list.is_at_end(), "settled tail at {height}");
                assert!(!list.reached_end(&settled), "tail stayed in view at {height}");
                let idle = rows.draw(&mut cx);
                assert!(list.is_at_end() && !list.scrolled(&idle) && !list.reached_end(&idle));
            }

            rows.heights.push(200.0);
            let jump = rows.draw(&mut cx);
            assert!(!list.scrolled(&jump) && !list.reached_end(&jump), "append jump");
            let settled = rows.draw(&mut cx);
            assert!(list.scrolled(&settled) && list.is_at_end() && !list.reached_end(&settled));

            rows.wheel(&mut cx, -60.0);
            let away = rows.draw(&mut cx);
            assert!(list.scrolled(&away) && !list.is_at_end() && !list.reached_end(&away));
            rows.wheel(&mut cx, -300.0);
            let offscreen = rows.draw(&mut cx);
            assert!(!list.is_at_end() && !list.reached_end(&offscreen));
            rows.wheel(&mut cx, 500.0);
            let back = rows.draw(&mut cx);
            assert!(list.scrolled(&back) && list.is_at_end() && list.reached_end(&back));
            let idle = rows.draw(&mut cx);
            assert!(!list.scrolled(&idle) && !list.reached_end(&idle));

            // Growing the penultimate row pushes a short footer out of view. The
            // footer re-enters on the second jump, one frame before the settled Scroll.
            let mut rows = TailRows::new(&mut cx, vec![40.0, 40.0, 40.0, 40.0, 40.0, 20.0], true, true, false);
            let list = rows.root.portal_list(&cx, ids!(list));
            for _ in 0..3 {
                rows.draw(&mut cx);
            }
            assert!(list.is_at_end());
            rows.heights[4] = 90.0;
            let reply_jump = rows.draw(&mut cx);
            assert!(!list.scrolled(&reply_jump) && !list.reached_end(&reply_jump));
            let footer_jump = rows.draw(&mut cx);
            assert!(!list.scrolled(&footer_jump) && list.reached_end(&footer_jump));
            let settled = rows.draw(&mut cx);
            assert!(list.scrolled(&settled) && list.is_at_end() && !list.reached_end(&settled));
            let idle = rows.draw(&mut cx);
            assert!(!list.scrolled(&idle) && !list.reached_end(&idle) && list.is_at_end());
        });
    }

    #[test]
    fn keep_end_on_resize_stays_at_end_on_shrink_and_resets_on_scroll_to_end() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let mut rows = TailRows::new(&mut cx, vec![40.0; 10], true, true, true);
            let list = rows.root.portal_list(&cx, ids!(list));
            for _ in 0..3 {
                rows.draw(&mut cx);
            }
            assert_eq!(list.first_id(), 7);
            assert!(list.is_at_end());

            let assert_tail = |id, pane_h: f64| {
                let slot = list.drawn_slot(id).expect("the tail row should be drawn");
                let bottom = slot.start + slot.size;
                assert!((bottom - pane_h).abs() < 0.01, "row {id} ends at {bottom}, expected {pane_h}");
                assert!(list.is_at_end(), "row {id} should be at the end on this draw");
            };
            rows.pane_h = 85.6;
            let actions = rows.draw(&mut cx);
            assert_tail(9, rows.pane_h);
            assert!(list.scrolled(&actions), "shrinking the viewport moved the anchor");
            let idle = rows.draw(&mut cx);
            assert!(!list.scrolled(&idle), "the settled anchor should stay quiet");

            rows.pane_h = 200.0;
            rows.heights[9] = 150.0;
            list.scroll_to_end(&mut cx);
            rows.draw(&mut cx);
            assert_tail(9, rows.pane_h);

            rows.pane_h = 85.6;
            rows.draw(&mut cx);
            assert_tail(9, rows.pane_h);
            rows.pane_h = 200.0;
            rows.heights.push(150.0);
            rows.draw(&mut cx);
            assert_tail(10, rows.pane_h);
        });
    }

    #[test]
    fn at_end_transition_without_pos_change_still_notifies_scroll() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let mut rows = TailRows::new(&mut cx, vec![40.0; 10], true, true, false);
            let list = rows.root.portal_list(&cx, ids!(list));
            for _ in 0..3 {
                rows.draw(&mut cx);
            }
            assert_eq!((list.first_id(), list.scroll_position()), (7, 0.0));
            assert!(list.is_at_end());
            rows.heights[9] = 70.0;
            let jump = rows.draw(&mut cx);
            assert!(!list.scrolled(&jump));
            rows.wheel(&mut cx, -30.0);
            let interrupted = rows.draw(&mut cx);
            assert_eq!((list.first_id(), list.scroll_position()), (7, 0.0));
            assert!(list.scrolled(&interrupted) && !list.is_at_end());

            let mut rows = TailRows::new(&mut cx, vec![35.0; 4], false, true, false);
            let list = rows.root.portal_list(&cx, ids!(list));
            rows.draw(&mut cx);
            rows.draw(&mut cx);
            assert_eq!((list.first_id(), list.scroll_position()), (0, 0.0));
            assert!(!list.is_at_end());
            for (height, at_end) in [(15.0, true), (35.0, false)] {
                rows.heights[3] = height;
                let actions = rows.draw(&mut cx);
                assert_eq!((list.first_id(), list.scroll_position()), (0, 0.0));
                assert_eq!(list.is_at_end(), at_end);
                assert!(list.scrolled(&actions) && !list.reached_end(&actions));
            }

            let mut rows = TailRows::new(&mut cx, vec![40.0; 10], true, false, false);
            let list = rows.root.portal_list(&cx, ids!(list));
            for _ in 0..2 {
                assert!(!list.scrolled(&rows.draw(&mut cx)));
            }
            rows.heights[9] = 70.0;
            for _ in 0..2 {
                assert!(!list.scrolled(&rows.draw(&mut cx)));
            }
            assert!(list.is_at_end());
            rows.wheel(&mut cx, -60.0);
            assert!(!list.scrolled(&rows.draw(&mut cx)) && !list.is_at_end());
        });
    }

    #[test]
    fn distance_to_end_counts_the_list_left_below_the_viewport() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let mut rows = TailRows::new(&mut cx, vec![40.0; 10], false, false, false);
            let list = rows.root.portal_list(&cx, ids!(list));
            assert_eq!(list.distance_to_end(), None, "nothing to measure before the first draw");
            rows.draw(&mut cx);
            assert_eq!(list.distance_to_end(), Some(400.0 - PANE.y));
            list.set_first_id_and_scroll(5, -10.0);
            rows.draw(&mut cx);
            assert_eq!(list.distance_to_end(), Some(400.0 - 210.0 - PANE.y));
            list.scroll_to_end(&mut cx);
            rows.draw(&mut cx);
            assert!(list.is_at_end());
            assert_eq!(list.distance_to_end(), Some(0.0));
        });
    }

    /// The move that takes a touch drag scrolls by all the travel since the press, or,
    /// when the list does not catch up, by that move's own step.
    #[test]
    fn a_drag_catches_up_with_the_finger_unless_turned_off() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            for (uid, catches_up) in [(1, true), (2, false)] {
                let mut rows = TailRows::new(&mut cx, vec![40.0; 10], false, false, false);
                let list = rows.root.portal_list(&cx, ids!(list));
                list.borrow_mut().unwrap().drag_catches_up = catches_up;
                rows.draw(&mut cx);
                let press = dvec2(150.0, 100.0);
                let time = uid as f64;
                rows.touch(&mut cx, uid, TouchState::Start, press, time);
                rows.touch(&mut cx, uid, TouchState::Move, press - dvec2(0.0, 3.0), time + 0.016);
                assert_eq!(list.borrow().unwrap().first_scroll, 0.0, "a step under the threshold scrolls nothing");
                rows.touch(&mut cx, uid, TouchState::Move, press - dvec2(0.0, 20.0), time + 0.032);
                let scrolled = -list.borrow().unwrap().first_scroll;
                assert_eq!(scrolled, if catches_up { 20.0 } else { 17.0 }, "catches up: {catches_up}");
                rows.touch(&mut cx, uid, TouchState::Stop, press - dvec2(0.0, 20.0), time + 0.2);
            }
        });
    }
