    //! A tipped control must sit exactly where the bare control sits. Each
    //! layout test draws the same row twice in one window-less pass, once
    //! bare and once tipped, one row-height apart, and compares the rects.
    //! The pointer tests at the end draw nothing: they hang a bubble and
    //! its pointer through the same function the layer draws with.
    use super::*;
    use crate::makepad_draw::cx_draw::CxDraw;
    use crate::makepad_draw::event::{DigitDevice, FingerCancelEvent, LongPressEvent, TouchPoint, TouchState, TouchUpdateEvent};
    use crate::makepad_script::{script, ScriptMod};

    fn cx() -> crate::PooledCx {
        crate::checkout_test_cx()
    }

    /// What a test draws into. The areas read after a draw live in the pass
    /// and the draw list, so the test keeps them for as long as it reads.
    struct Target {
        pass: DrawPass,
        draw_list: DrawList2d,
        size: DVec2,
    }

    impl Target {
        fn new(cx: &mut Cx, size: DVec2) -> Self {
            let pass = DrawPass::new(cx);
            pass.set_size(cx, size);
            let draw_list = DrawList2d::new(cx);
            Target { pass, draw_list, size }
        }

        /// One frame of `root`, to completion.
        fn draw(&mut self, cx: &mut Cx, root: &mut View) {
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&self.pass, None);
            self.draw_list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(self.size, Layout::flow_overlay());
            let walk = root.walk;
            root.draw_walk_all(&mut cx2d, &mut Scope::empty(), walk);
            cx2d.end_pass_sized_turtle();
            self.draw_list.end(&mut cx2d);
            cx2d.end_pass(&self.pass);
        }
    }

    /// The widget reached from `root` by child indices, stepping through a
    /// tip the way the widget tree does.
    fn at(root: &View, path: &[usize]) -> WidgetRef {
        let mut widget = root.children[path[0]].1.clone();
        for &index in &path[1..] {
            let mut children = Vec::new();
            widget.children(&mut |_, child| children.push(child));
            widget = children.into_iter().nth(index).expect("no such child");
        }
        widget
    }

    fn rect(cx: &Cx, widget: &WidgetRef) -> Rect {
        widget.area().rect(cx)
    }

    fn below(rect: Rect, dy: f64) -> Rect {
        Rect { pos: rect.pos + dvec2(0.0, dy), size: rect.size }
    }

    fn view(cx: &mut Cx, source: ScriptMod) -> View {
        cx.with_vm(|vm| {
            let value = vm.eval(source);
            View::script_from_value(vm, value)
        })
    }

    fn tip(cx: &mut Cx, source: ScriptMod) -> Tip {
        cx.with_vm(|vm| {
            let value = vm.eval(source);
            Tip::script_from_value(vm, value)
        })
    }

    /// The walk a parent lays out for a wrapper around one control is that
    /// control's walk as it is when asked, not the wrapper's and not a copy;
    /// around several controls it is the wrapper's own again.
    #[test]
    fn a_tip_around_one_control_walks_as_the_control_does_now() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let mut one = tip(&mut cx, script! {
            use mod.prelude.widgets.*
            Tip{ text: "one" width: 33 height: 44
                View{ width: Fill{min: 20. max: 120.} height: 12 margin: Inset{left: 3} }
            }
        });
        let walk = one.walk(&mut cx);
        assert_eq!(walk.width, Size::Fill { weight: 100.0, basis: FitBound::Abs(0.0), shrink: 0.0, min: Some(20.0), max: Some(120.0) });
        assert_eq!(walk.height, Size::Fixed(12.0));
        assert_eq!(walk.margin.left, 3.0);

        // A host resizing the control at runtime, as a splitter turning does.
        one.view.children[0].1.borrow_mut::<View>().unwrap().walk.height = Size::fill();
        assert!(one.walk(&mut cx).height.is_fill(), "the walk is read when asked");

        let mut several = tip(&mut cx, script! {
            use mod.prelude.widgets.*
            Tip{ text: "several" width: 33 height: 44
                View{ width: 10 height: 12 }
                View{ width: 10 height: 12 }
            }
        });
        let walk = several.walk(&mut cx);
        assert_eq!(walk.width, Size::Fixed(33.0));
        assert_eq!(walk.height, Size::Fixed(44.0));
        });
    }

    /// A bounded Fill with a margin beside a fixed sibling: the box keeps its
    /// ceiling, its margin is counted once, and the sibling follows it
    /// directly rather than after a wrapper that took the whole Fill share.
    #[test]
    fn a_bounded_fill_with_a_margin_lands_where_the_bare_control_does() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let mut root = view(&mut cx, script! {
            use mod.prelude.widgets.*
            View{ width: 600 height: 80 flow: Down
                View{ width: Fill height: 40 flow: Right spacing: 4
                    View{ width: Fill{min: 20. max: 120.} height: 20 margin: Inset{left: 3 top: 2} }
                    View{ width: 50 height: 20 }
                }
                View{ width: Fill height: 40 flow: Right spacing: 4
                    Tip{ text: "tipped"
                        View{ width: Fill{min: 20. max: 120.} height: 20 margin: Inset{left: 3 top: 2} }
                    }
                    View{ width: 50 height: 20 }
                }
            }
        });
        let mut target = Target::new(&mut cx, dvec2(600.0, 80.0));
        target.draw(&mut cx, &mut root);

        let bare = rect(&cx, &at(&root, &[0, 0]));
        let tipped = rect(&cx, &at(&root, &[1, 0, 0]));
        // A Fill's bounds hold its margin box: 120 less the 3 of margin.
        assert_eq!(bare.size.x, 117.0, "the bare box keeps its ceiling");
        assert_eq!(below(bare, 40.0), tipped);
        assert_eq!(rect(&cx, &at(&root, &[1, 0])), tipped, "the tip hangs from the control's rect");
        assert_eq!(below(rect(&cx, &at(&root, &[0, 1])), 40.0), rect(&cx, &at(&root, &[1, 1])));
        });
    }

    /// A control whose walk the host turns at runtime: a grip that is a
    /// full-width bar while its row is stacked and a full-height bar once the
    /// row runs sideways. The wrapper follows both ways, and the Fill beside
    /// it keeps the share the bare layout gives it.
    #[test]
    fn a_walk_turned_at_runtime_moves_the_wrapper_with_it() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let mut root = view(&mut cx, script! {
            use mod.prelude.widgets.*
            View{ width: 400 height: 200 flow: Down
                View{ width: Fill height: 100 flow: Right
                    View{ width: Fill height: Fill }
                    View{ width: Fill height: 7 }
                    View{ width: 100 height: Fill }
                }
                View{ width: Fill height: 100 flow: Right
                    View{ width: Fill height: Fill }
                    Tip{ text: "grip" View{ width: Fill height: 7 } }
                    View{ width: 100 height: Fill }
                }
            }
        });
        let mut target = Target::new(&mut cx, dvec2(400.0, 200.0));
        let compare = |cx: &Cx, root: &View| {
            for (bare, tipped) in [(vec![0, 0], vec![1, 0]), (vec![0, 1], vec![1, 1, 0]), (vec![0, 2], vec![1, 2])] {
                assert_eq!(
                    below(rect(cx, &at(root, &bare)), 100.0),
                    rect(cx, &at(root, &tipped)),
                    "{bare:?} against {tipped:?}"
                );
            }
        };
        target.draw(&mut cx, &mut root);
        compare(&cx, &root);

        for grip in [at(&root, &[0, 1]), at(&root, &[1, 1, 0])] {
            let mut grip = grip.borrow_mut::<View>().unwrap();
            grip.walk.width = Size::Fixed(7.0);
            grip.walk.height = Size::fill();
        }
        target.draw(&mut cx, &mut root);
        compare(&cx, &root);
        let grip = rect(&cx, &at(&root, &[1, 1, 0]));
        assert_eq!(grip.size, dvec2(7.0, 100.0), "the turned grip is full height");
        assert_eq!(rect(&cx, &at(&root, &[1, 0])).size.x, 293.0, "the Fill beside it takes the rest");
        });
    }

    /// A wrapper around a hidden control is hidden itself, so its row closes
    /// up exactly as it does for the bare hidden control.
    #[test]
    fn a_hidden_control_leaves_no_gap_for_its_tip() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let mut root = view(&mut cx, script! {
            use mod.prelude.widgets.*
            View{ width: 300 height: 60 flow: Down
                View{ width: Fill height: 30 flow: Right spacing: 10
                    View{ visible: false width: Fill height: 20 }
                    View{ width: 50 height: 20 }
                }
                View{ width: Fill height: 30 flow: Right spacing: 10
                    Tip{ text: "hidden" View{ visible: false width: Fill height: 20 } }
                    View{ width: 50 height: 20 }
                }
            }
        });
        assert!(!at(&root, &[1, 0]).visible());
        let mut target = Target::new(&mut cx, dvec2(300.0, 60.0));
        target.draw(&mut cx, &mut root);
        assert_eq!(below(rect(&cx, &at(&root, &[0, 1])), 30.0), rect(&cx, &at(&root, &[1, 1])));
        });
    }

    /// A control that yields mid-draw hands its step up through the wrapper
    /// and is resumed through it, finishing where the bare control would.
    #[test]
    fn a_yielding_control_resumes_through_its_tip() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let mut root = view(&mut cx, script! {
            use mod.prelude.widgets.*
            View{ width: 200 height: 20 flow: Right
                Tip{ text: "step" TurtleStep{ width: 30 height: 20 } }
                View{ width: 40 height: 20 }
            }
        });
        let target = Target::new(&mut cx, dvec2(200.0, 20.0));
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        let mut cx2d = Cx2d::new(&mut draw);
        let mut draw_list = target.draw_list;
        cx2d.begin_pass(&target.pass, None);
        draw_list.begin_always(&mut cx2d);
        cx2d.begin_root_turtle(target.size, Layout::flow_overlay());
        let walk = root.walk;
        assert!(root.draw_walk(&mut cx2d, &mut Scope::empty(), walk).is_step());
        assert!(root.draw_walk(&mut cx2d, &mut Scope::empty(), walk).is_done());
        cx2d.end_pass_sized_turtle();
        draw_list.end(&mut cx2d);
        cx2d.end_pass(&target.pass);
        drop(cx2d);
        drop(draw);
        assert_eq!(rect(&cx, &at(&root, &[1])).pos.x, 30.0);
        });
    }

    fn tip_layer(cx: &mut Cx) -> TipLayer {
        cx.with_vm(|vm| {
            let value = vm.eval(script! {
                use mod.prelude.widgets.*
                TipLayer{}
            });
            TipLayer::script_from_value(vm, value)
        })
    }

    /// The tip the layer holds, pending or on screen.
    fn held(layer: &TipLayer) -> Option<String> {
        layer.pending.as_ref().or(layer.showing.as_ref()).map(|tip| tip.text.clone())
    }

    /// Hands `event` to `root` and to `layer` the way a window does, then
    /// the reports the tree made, and says which tip the layer then holds.
    fn deliver(cx: &mut Cx, root: &mut View, layer: &mut TipLayer, event: &Event) -> Option<String> {
        deliver_actions(cx, root, layer, event);
        held(layer)
    }

    fn deliver_actions(cx: &mut Cx, root: &mut View, layer: &mut TipLayer, event: &Event) -> ActionsBuf {
        let reports = Event::Actions(cx.capture_actions(|cx| root.handle_event(cx, event, &mut Scope::empty())));
        layer.handle_event(cx, event, &mut Scope::empty());
        layer.handle_event(cx, &reports, &mut Scope::empty());
        let Event::Actions(actions) = reports else { unreachable!() };
        actions
    }

    /// Lets a key focus asked for during the last dispatch change hands the
    /// way the platform does, once actions drain, and reports the change.
    fn settle_focus(cx: &mut Cx, root: &mut View, layer: &mut TipLayer) -> Option<String> {
        settle_focus_actions(cx, root, layer);
        held(layer)
    }

    fn settle_focus_actions(cx: &mut Cx, root: &mut View, layer: &mut TipLayer) -> ActionsBuf {
        let prev = cx.key_focus();
        cx.action(());
        cx.handle_actions();
        let focus = cx.key_focus();
        if focus != prev {
            deliver_actions(cx, root, layer, &Event::KeyFocus(KeyFocusEvent { prev, focus }))
        } else {
            Vec::new()
        }
    }

    /// Moves the key focus to `to` the way the platform does, lets `root`
    /// report it, hands the reports to `layer`, and says which tip the
    /// layer then holds, pending or on screen.
    fn focus(cx: &mut Cx, root: &mut View, layer: &mut TipLayer, to: Area) -> Option<String> {
        cx.set_key_focus(to);
        let held = settle_focus(cx, root, layer);
        assert_eq!(cx.key_focus(), to);
        held
    }

    fn middle(cx: &Cx, widget: &WidgetRef) -> DVec2 {
        let rect = rect(cx, widget);
        rect.pos + rect.size * 0.5
    }

    /// Tabbing along a row of tipped controls shows each control's tip in
    /// turn, forward as well as back. A row visits its last child first, so
    /// moving forward the newcomer reports before the control it left, and
    /// that control's HoverOut must not take the new tip down. Nor may a
    /// control losing focus take down a tip somebody else raised.
    #[test]
    fn focus_moving_along_tipped_controls_keeps_the_tip_it_reached() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        // The layer times its reveal against the app clock.
        cx.init_cx_os();
        let mut root = view(&mut cx, script! {
            use mod.prelude.widgets.*
            View{ width: 300 height: 20 flow: Right
                Tip{ text: "first" View{ width: 50 height: 20 } }
                Tip{ text: "second" View{ width: 50 height: 20 } }
                Tip{ text: "third" View{ width: 50 height: 20 } }
            }
        });
        let mut layer = tip_layer(&mut cx);
        let mut target = Target::new(&mut cx, dvec2(300.0, 20.0));
        target.draw(&mut cx, &mut root);
        let control = |root: &View, index: usize| at(root, &[index]).area();

        let to = control(&root, 0);
        assert_eq!(focus(&mut cx, &mut root, &mut layer, to).as_deref(), Some("first"));
        let to = control(&root, 1);
        assert_eq!(focus(&mut cx, &mut root, &mut layer, to).as_deref(), Some("second"), "forward");
        let to = control(&root, 2);
        assert_eq!(focus(&mut cx, &mut root, &mut layer, to).as_deref(), Some("third"), "forward again");
        let to = control(&root, 0);
        assert_eq!(focus(&mut cx, &mut root, &mut layer, to).as_deref(), Some("first"), "back");
        assert_eq!(focus(&mut cx, &mut root, &mut layer, Area::Empty), None, "focus gone, tip gone");

        // A host raises a tip of its own while a tipped control holds focus.
        let to = control(&root, 1);
        focus(&mut cx, &mut root, &mut layer, to);
        let host = root.widget_uid();
        let actions = cx.capture_actions(|cx| {
            cx.widget_action(host, TipAction::HoverIn("host".to_string(), Rect::default()))
        });
        layer.handle_event(&mut cx, &Event::Actions(actions), &mut Scope::empty());
        assert_eq!(focus(&mut cx, &mut root, &mut layer, Area::Empty).as_deref(), Some("host"));
        });
    }

    /// A control that hides with its tip up takes the tip with it, on the next event of any
    /// kind: nothing else would, with the pointer still or the key focus left behind on it. A
    /// control whose row hides does too, on the next actions.
    #[test]
    fn a_control_that_hides_takes_its_tip_with_it() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        cx.init_cx_os();
        let mut root = view(&mut cx, script! {
            use mod.prelude.widgets.*
            View{ width: 300 height: 20 flow: Right
                Tip{ text: "first" View{ width: 50 height: 20 } }
                View{ width: 100 height: 20 Tip{ text: "in a row" View{ width: 50 height: 20 } } }
            }
        });
        let mut layer = tip_layer(&mut cx);
        let mut target = Target::new(&mut cx, dvec2(300.0, 20.0));
        target.draw(&mut cx, &mut root);
        let to = at(&root, &[0]).area();
        assert_eq!(focus(&mut cx, &mut root, &mut layer, to).as_deref(), Some("first"));
        assert_eq!(deliver(&mut cx, &mut root, &mut layer, &Event::Signal).as_deref(), Some("first"), "the control is still there");
        at(&root, &[0, 0]).set_visible(&mut cx, false);
        assert_eq!(deliver(&mut cx, &mut root, &mut layer, &Event::Signal), None, "the control went, and the tip");
        // The row holding a tipped control hides (removed with its own button): the next
        // actions, all that reach a hidden subtree, take the tip down.
        let to = at(&root, &[1, 0]).area();
        assert_eq!(focus(&mut cx, &mut root, &mut layer, to).as_deref(), Some("in a row"));
        at(&root, &[1]).set_visible(&mut cx, false);
        let none = cx.capture_actions(|_| {});
        assert_eq!(deliver(&mut cx, &mut root, &mut layer, &Event::Actions(none)), None, "the row went, and the tip");
        });
    }

    /// A tip the key focus raised is there to say what the control is. Once
    /// the control is typed into, edited or activated from the keyboard, the
    /// reader knows, and the tip goes rather than sit over whatever the
    /// typing is for. It stays gone until the focus moves again. Keys that
    /// only move about leave it, and a tip the pointer raised over another
    /// control is not the typing's to take down.
    #[test]
    fn typing_into_a_control_takes_down_the_tip_its_focus_raised() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        cx.init_cx_os();
        let mut root = view(&mut cx, script! {
            use mod.prelude.widgets.*
            View{ width: 300 height: 20 flow: Right
                Tip{ text: "search" View{ width: 50 height: 20 } }
                Tip{ text: "sync" View{ width: 50 height: 20 } }
                Tip{ text: "pointer" Button{ text: "p" width: 50 height: 20 } }
            }
        });
        let mut layer = tip_layer(&mut cx);
        let mut target = Target::new(&mut cx, dvec2(300.0, 20.0));
        target.draw(&mut cx, &mut root);
        let control = |root: &View, index: usize| at(root, &[index]).area();
        let text = |input: &str| {
            Event::TextInput(TextInputEvent { input: input.to_string(), ..Default::default() })
        };
        let key = |key_code| {
            Event::KeyDown(KeyEvent { key_code, is_repeat: false, modifiers: KeyModifiers::default(), time: 0.0 })
        };

        let to = control(&root, 0);
        assert_eq!(focus(&mut cx, &mut root, &mut layer, to).as_deref(), Some("search"));
        assert_eq!(
            deliver(&mut cx, &mut root, &mut layer, &key(KeyCode::ArrowLeft)).as_deref(),
            Some("search"),
            "a caret moving is not typing"
        );
        assert_eq!(deliver(&mut cx, &mut root, &mut layer, &text("a")), None, "typed into");
        assert_eq!(deliver(&mut cx, &mut root, &mut layer, &key(KeyCode::ArrowLeft)), None, "and it stays gone");
        assert_eq!(deliver(&mut cx, &mut root, &mut layer, &text("b")), None);

        // Each key that edits or activates does the same, from a tip the
        // focus has just raised afresh.
        for (index, key_code) in [KeyCode::Backspace, KeyCode::Delete, KeyCode::ReturnKey, KeyCode::Space]
            .into_iter()
            .enumerate()
        {
            let to = control(&root, (index + 1) % 2);
            let raised = focus(&mut cx, &mut root, &mut layer, to);
            assert!(raised.is_some(), "focus moving brings a tip back before {key_code:?}");
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &key(key_code)), None, "{key_code:?}");
        }

        // The focus moves on, the pointer comes to rest on another control,
        // and the typing goes on in the focused one.
        let to = control(&root, 1);
        assert_eq!(focus(&mut cx, &mut root, &mut layer, to).as_deref(), Some("sync"));
        let over = Event::MouseMove(MouseMoveEvent {
            abs: middle(&cx, &at(&root, &[2])),
            lock_delta: DVec2::default(),
            window_id: WindowId(1, 1),
            modifiers: KeyModifiers::default(),
            time: 0.0,
            handled: std::cell::Cell::new(Area::Empty),
        });
        assert_eq!(deliver(&mut cx, &mut root, &mut layer, &over).as_deref(), Some("pointer"));
        assert_eq!(
            deliver(&mut cx, &mut root, &mut layer, &text("c")).as_deref(),
            Some("pointer"),
            "typing elsewhere leaves the pointer's tip"
        );
        });
    }

    /// A finger has no hover. A tap hands a tipped button the key focus, and
    /// that focus is the press's, not a keyboard arrival: no tip, neither on
    /// the press nor after it. A tip already up goes the moment a finger
    /// lands, as it does under a mouse press. The tip a finger can have is
    /// the long press's: it shows at once while the finger is held and goes
    /// when the finger lifts.
    #[test]
    fn a_finger_shows_a_tip_only_while_a_long_press_holds_it() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        cx.init_cx_os();
        let mut root = view(&mut cx, script! {
            use mod.prelude.widgets.*
            View{ width: 300 height: 20 flow: Right
                Tip{ text: "other" View{ width: 50 height: 20 } }
                Tip{ text: "tap" Button{ text: "t" width: 50 height: 20 } }
            }
        });
        let mut layer = tip_layer(&mut cx);
        let mut target = Target::new(&mut cx, dvec2(300.0, 20.0));
        target.draw(&mut cx, &mut root);
        let button = at(&root, &[1]);
        let abs = middle(&cx, &button);
        let touch = |uid: u64, state: TouchState| {
            Event::TouchUpdate(TouchUpdateEvent {
                time: 0.0,
                window_id: WindowId(1, 1),
                modifiers: KeyModifiers::default(),
                touches: vec![TouchPoint {
                    state,
                    abs,
                    time: 0.0,
                    uid,
                    rotation_angle: 0.0,
                    force: 1.0,
                    radius: dvec2(1.0, 1.0),
                    handled: std::cell::Cell::new(Area::Empty),
                    sweep_lock: std::cell::Cell::new(Area::Empty),
                }],
            })
        };

        // A tap: the finger lands, the finger lifts, and the button takes the focus.
        assert_eq!(deliver(&mut cx, &mut root, &mut layer, &touch(1, TouchState::Start)), None);
        assert_eq!(
            deliver(&mut cx, &mut root, &mut layer, &touch(1, TouchState::Stop)),
            None,
            "the tap leaves no tip"
        );
        assert_eq!(settle_focus(&mut cx, &mut root, &mut layer), None, "nor does the tap's focus raise one");
        assert!(cx.has_key_focus(button.area()), "the tap did hand the button the focus");

        // A tip up when a finger lands goes with the press.
        let to = at(&root, &[0]).area();
        assert_eq!(focus(&mut cx, &mut root, &mut layer, to).as_deref(), Some("other"));
        assert_eq!(
            deliver(&mut cx, &mut root, &mut layer, &touch(2, TouchState::Start)),
            None,
            "a finger landing takes a tip down"
        );
        assert_eq!(settle_focus(&mut cx, &mut root, &mut layer), None);
        assert_eq!(deliver(&mut cx, &mut root, &mut layer, &touch(2, TouchState::Stop)), None);

        // A long press.
        assert_eq!(deliver(&mut cx, &mut root, &mut layer, &touch(3, TouchState::Start)), None);
        assert_eq!(settle_focus(&mut cx, &mut root, &mut layer), None);
        let long_press = |uid: u64| {
            Event::LongPress(LongPressEvent { window_id: WindowId(1, 1), abs, uid, time: 0.5 })
        };
        assert_eq!(
            deliver(&mut cx, &mut root, &mut layer, &long_press(9)),
            None,
            "another finger's long press"
        );
        assert_eq!(deliver(&mut cx, &mut root, &mut layer, &long_press(3)).as_deref(), Some("tap"));
        assert_eq!(
            layer.showing.as_ref().map(|tip| tip.text.as_str()),
            Some("tap"),
            "the hold was the dwell: on screen now"
        );
        assert_eq!(
            deliver(&mut cx, &mut root, &mut layer, &touch(3, TouchState::Stable)).as_deref(),
            Some("tap"),
            "while the finger is held"
        );
        assert_eq!(
            deliver(&mut cx, &mut root, &mut layer, &touch(3, TouchState::Stop)),
            None,
            "lifted, gone"
        );
        });
    }

    /// A pressed control drops its tip, and a tip never covers live controls: the press takes it
    /// down (the tip reports it itself, not only the layer's own press rule), it stays down while
    /// the pointer stays, and it comes back once the pointer has left and returned. A raised tip
    /// whose text goes empty, or whose control hides, goes on the next event.
    #[test]
    fn a_pressed_or_emptied_or_hidden_control_drops_its_tip() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        cx.init_cx_os();
        let mut root = view(&mut cx, script! {
            use mod.prelude.widgets.*
            View{ width: 300 height: 20 flow: Right
                call_tip := Tip{ text: "call" Button{ text: "c" width: 50 height: 20 } }
                mute_tip := Tip{ text: "mute" Button{ text: "m" width: 50 height: 20 } }
                Tip{ text: "away" Button{ text: "a" width: 50 height: 20 } }
            }
        });
        let mut layer = tip_layer(&mut cx);
        let mut target = Target::new(&mut cx, dvec2(300.0, 20.0));
        target.draw(&mut cx, &mut root);
        let over = |cx: &Cx, root: &View, index: usize| {
            Event::MouseMove(MouseMoveEvent {
                abs: middle(cx, &at(root, &[index])),
                lock_delta: DVec2::default(),
                window_id: WindowId(1, 1),
                modifiers: KeyModifiers::default(),
                time: 0.0,
                handled: std::cell::Cell::new(Area::Empty),
            })
        };
        let down = |cx: &Cx, root: &View, index: usize| {
            Event::MouseDown(MouseDownEvent {
                abs: middle(cx, &at(root, &[index])),
                button: MouseButton::PRIMARY,
                window_id: WindowId(1, 1),
                modifiers: KeyModifiers::default(),
                handled: std::cell::Cell::new(Area::Empty),
                time: 0.0,
            })
        };
        let hover_outs = |cx: &mut Cx, root: &mut View, event: &Event| {
            let actions = cx.capture_actions(|cx| root.handle_event(cx, event, &mut Scope::empty()));
            actions
                .iter()
                .filter_map(|a| a.as_widget_action())
                .filter(|a| matches!(a.cast::<TipAction>(), TipAction::HoverOut))
                .count()
        };

        // The press.
        let e = over(&cx, &root, 0);
        assert_eq!(deliver(&mut cx, &mut root, &mut layer, &e).as_deref(), Some("call"));
        let update = |cx: &mut Cx, root: &mut View, target: &mut Target, layer: &mut TipLayer| {
            let actions = cx.capture_actions(|cx| target.draw(cx, root));
            layer.handle_event(cx, &Event::Actions(actions), &mut Scope::empty());
        };
        let timer = layer.timer;
        root.tip(&cx, ids!(call_tip)).set_text(&mut cx, "pending");
        update(&mut cx, &mut root, &mut target, &mut layer);
        assert!(layer.timer.0 == timer.0 && layer.pending.as_ref().is_some_and(|t| t.text == "pending"),
            "updating the pending owner's words keeps its original dwell");
        layer.show_pending(&mut cx);
        root.tip(&cx, ids!(call_tip)).set_text(&mut cx, "shown");
        update(&mut cx, &mut root, &mut target, &mut layer);
        assert!(layer.showing.as_ref().is_some_and(|t| t.text == "shown"), "the visible tip follows its text on the next draw without a focus or pointer move");
        root.tip(&cx, ids!(mute_tip)).set_text(&mut cx, "away");
        update(&mut cx, &mut root, &mut target, &mut layer);
        assert!(layer.showing.as_ref().is_some_and(|t| t.text == "shown"), "changing a tip that is neither hovered nor focused leaves the visible tip alone");
        root.tip(&cx, ids!(call_tip)).set_text(&mut cx, "call");
        root.tip(&cx, ids!(mute_tip)).set_text(&mut cx, "mute");
        let e = down(&cx, &root, 0);
        assert_eq!(hover_outs(&mut cx, &mut root, &e), 1, "the pressed control's tip reports itself down");
        assert_eq!(deliver(&mut cx, &mut root, &mut layer, &e), None, "a press drops the tip");
        let e = over(&cx, &root, 0);
        assert_eq!(deliver(&mut cx, &mut root, &mut layer, &e), None, "the pointer staying does not raise it again");
        let e = over(&cx, &root, 1);
        assert_eq!(deliver(&mut cx, &mut root, &mut layer, &e).as_deref(), Some("mute"), "another control's tip rises");
        let e = over(&cx, &root, 0);
        assert_eq!(
            deliver(&mut cx, &mut root, &mut layer, &e).as_deref(),
            Some("call"),
            "left and back: the tip rises again"
        );

        // The text goes empty under a raised tip.
        let e = over(&cx, &root, 1);
        assert_eq!(deliver(&mut cx, &mut root, &mut layer, &e).as_deref(), Some("mute"));
        at(&root, &[1]).borrow_mut::<Tip>().unwrap().text = String::new();
        assert_eq!(deliver(&mut cx, &mut root, &mut layer, &Event::Signal), None, "emptied text drops a raised tip");

        // The control hides under a raised tip.
        let e = over(&cx, &root, 2);
        assert_eq!(deliver(&mut cx, &mut root, &mut layer, &e).as_deref(), Some("away"));
        at(&root, &[2, 0]).set_visible(&mut cx, false);
        assert_eq!(deliver(&mut cx, &mut root, &mut layer, &Event::Signal), None, "a hidden control drops its tip");
        });
    }

    fn a11y_req(node: a11y_tree::NodeId, action: a11y_tree::Actions) -> Event {
        Event::A11yAction(a11y_tree::ActionRequest { req: 1, node, action, arg: a11y_tree::ActionArg::None })
    }

    fn mouse_move(abs: DVec2) -> Event {
        Event::MouseMove(MouseMoveEvent {
            abs,
            lock_delta: DVec2::default(),
            window_id: WindowId(1, 1),
            modifiers: KeyModifiers::default(),
            time: 0.0,
            handled: std::cell::Cell::new(Area::Empty),
        })
    }

    fn mouse_down(abs: DVec2, button: MouseButton) -> Event {
        Event::MouseDown(MouseDownEvent {
            abs,
            button,
            window_id: WindowId(1, 1),
            modifiers: KeyModifiers::default(),
            handled: std::cell::Cell::new(Area::Empty),
            time: 0.0,
        })
    }

    fn mouse_up(abs: DVec2, button: MouseButton) -> Event {
        Event::MouseUp(MouseUpEvent {
            abs,
            button,
            window_id: WindowId(1, 1),
            modifiers: KeyModifiers::default(),
            time: 0.0,
        })
    }

    fn tip_reports(actions: &Actions) -> Vec<(WidgetUid, TipAction)> {
        actions.iter().filter_map(|a| {
            let a = a.as_widget_action()?;
            Some((a.widget_uid, a.action.downcast_ref::<TipAction>()?.clone()))
        }).collect()
    }

    #[test]
    fn a11y_press_on_wrapped_control_suppresses_and_drops_its_tip() {
        use crate::button::ButtonAction;
        use a11y_tree::{Actions as A, NodeId};
        crate::on_test_cx(|| {
            let mut cx = cx();
            cx.init_cx_os();
            let mut root = view(&mut cx, script! {
                use mod.prelude.widgets.*
                View{ width: 300 height: 20 flow: Right
                    Tip{ text: "save" Button{ text: "s" width: 50 height: 20 } }
                    Tip{ text: "toggle" CheckBox{ text: "t" width: 50 height: 20 } }
                    Tip{ text: "nested" View{ width: 50 height: 20 Button{ text: "n" width: 50 height: 20 } } }
                }
            });
            let mut layer = tip_layer(&mut cx);
            let mut target = Target::new(&mut cx, dvec2(300.0, 20.0));
            target.draw(&mut cx, &mut root);
            let save_tip = at(&root, &[0]).widget_uid();
            let save = at(&root, &[0, 0]);
            let toggle_tip = at(&root, &[1]).widget_uid();
            let toggle = at(&root, &[1, 0]);
            let nested = at(&root, &[2, 0, 0]);
            let over_save = middle(&cx, &save);
            let over_nested = middle(&cx, &nested);
            let away = dvec2(280.0, 10.0);
            let press = a11y_req(NodeId::widget(save.widget_uid().0), A::PRESS);

            let actions = deliver_actions(&mut cx, &mut root, &mut layer, &press);
            assert!(actions.filter_widget_actions(save.widget_uid()).any(|a| matches!(a.cast(), ButtonAction::Clicked(_))));
            assert!(tip_reports(&actions).is_empty(), "pressing the idle button requested a tip");
            let actions = settle_focus_actions(&mut cx, &mut root, &mut layer);
            assert!(cx.has_key_focus(save.area()));
            assert!(tip_reports(&actions).is_empty(), "focus from the press requested a tip");
            assert_eq!(held(&layer), None);

            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &mouse_move(over_save)).as_deref(), Some("save"));
            let actions = deliver_actions(&mut cx, &mut root, &mut layer, &press);
            assert_eq!(tip_reports(&actions), [(save_tip, TipAction::HoverOut)]);
            assert_eq!(held(&layer), None);
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &mouse_move(over_save)), None);
            deliver(&mut cx, &mut root, &mut layer, &mouse_move(away));
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &mouse_move(over_save)).as_deref(), Some("save"));
            deliver(&mut cx, &mut root, &mut layer, &mouse_move(away));

            for action in [A::TOGGLE, A::SELECT] {
                assert_eq!(focus(&mut cx, &mut root, &mut layer, toggle.area()).as_deref(), Some("toggle"));
                let req = a11y_req(NodeId::widget(toggle.widget_uid().0), action);
                let actions = deliver_actions(&mut cx, &mut root, &mut layer, &req);
                assert_eq!(tip_reports(&actions), [(toggle_tip, TipAction::HoverOut)]);
                assert_eq!(held(&layer), None);
                focus(&mut cx, &mut root, &mut layer, Area::Empty);
            }

            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &mouse_move(over_nested)).as_deref(), Some("nested"));
            let req = a11y_req(NodeId::widget(nested.widget_uid().0), A::PRESS);
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &req), None);
            assert_eq!(settle_focus(&mut cx, &mut root, &mut layer), None);
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &mouse_move(over_save)).as_deref(), Some("save"));
            let req = a11y_req(NodeId::part(save.widget_uid().0, 1), A::PRESS);
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &req), None);
        });
    }

    #[test]
    fn mouse_press_still_drops_and_suppresses_focus_tip() {
        crate::on_test_cx(|| {
            let mut cx = cx();
            cx.init_cx_os();
            let mut root = view(&mut cx, script! {
                use mod.prelude.widgets.*
                View{ width: 100 height: 20
                    Tip{ text: "save" Button{ text: "s" width: 50 height: 20 } }
                }
            });
            let mut layer = tip_layer(&mut cx);
            let mut target = Target::new(&mut cx, dvec2(100.0, 20.0));
            target.draw(&mut cx, &mut root);
            let save = at(&root, &[0, 0]);
            let abs = middle(&cx, &save);
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &mouse_move(abs)).as_deref(), Some("save"));
            let down = Event::MouseDown(MouseDownEvent {
                abs,
                button: MouseButton::PRIMARY,
                window_id: WindowId(1, 1),
                modifiers: KeyModifiers::default(),
                handled: std::cell::Cell::new(Area::Empty),
                time: 0.0,
            });
            let actions = deliver_actions(&mut cx, &mut root, &mut layer, &down);
            assert_eq!(tip_reports(&actions), [(at(&root, &[0]).widget_uid(), TipAction::HoverOut)]);
            assert_eq!(held(&layer), None);
            let actions = settle_focus_actions(&mut cx, &mut root, &mut layer);
            assert!(cx.has_key_focus(save.area()));
            assert!(tip_reports(&actions).is_empty(), "focus from the mouse press requested a tip");
            assert_eq!(held(&layer), None);
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &mouse_move(abs)), None);
            deliver(&mut cx, &mut root, &mut layer, &mouse_move(dvec2(90.0, 10.0)));
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &mouse_move(abs)).as_deref(), Some("save"));
        });
    }

    #[test]
    fn tab_focus_without_press_still_shows_tip_including_after_a11y_press() {
        use a11y_tree::{Actions as A, NodeId};
        crate::on_test_cx(|| {
            let mut cx = cx();
            cx.init_cx_os();
            let mut root = view(&mut cx, script! {
                use mod.prelude.widgets.*
                View{ width: 100 height: 20 flow: Right
                    Tip{ text: "first" Button{ text: "1" width: 50 height: 20 } }
                    Tip{ text: "second" Button{ text: "2" width: 50 height: 20 } }
                }
            });
            let mut layer = tip_layer(&mut cx);
            let mut target = Target::new(&mut cx, dvec2(100.0, 20.0));
            target.draw(&mut cx, &mut root);
            let first_tip = at(&root, &[0]);
            let first = at(&root, &[0, 0]);
            let second = at(&root, &[1, 0]);
            let tab = Event::KeyDown(KeyEvent {
                key_code: KeyCode::Tab, is_repeat: false, modifiers: KeyModifiers::default(), time: 0.0,
            });
            let press = a11y_req(NodeId::widget(first.widget_uid().0), A::PRESS);

            deliver(&mut cx, &mut root, &mut layer, &tab);
            assert_eq!(focus(&mut cx, &mut root, &mut layer, first.area()).as_deref(), Some("first"));
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &press), None);
            assert_eq!(settle_focus(&mut cx, &mut root, &mut layer), None);
            for (button, text) in [(&second, "second"), (&first, "first")] {
                deliver(&mut cx, &mut root, &mut layer, &tab);
                assert_eq!(focus(&mut cx, &mut root, &mut layer, button.area()).as_deref(), Some(text));
            }

            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &press), None);
            assert_eq!(settle_focus(&mut cx, &mut root, &mut layer), None);
            assert!(first_tip.borrow::<Tip>().unwrap().pressed);
            for (button, text) in [(&second, "second"), (&first, "first")] {
                let req = a11y_req(NodeId::widget(button.widget_uid().0), A::FOCUS);
                deliver(&mut cx, &mut root, &mut layer, &req);
                assert!(!first_tip.borrow::<Tip>().unwrap().pressed, "FOCUS clears the press before focus moves");
                assert_eq!(focus(&mut cx, &mut root, &mut layer, button.area()).as_deref(), Some(text));
            }
        });
    }

    #[test]
    fn a11y_press_on_another_widget_does_not_affect_this_tip() {
        use a11y_tree::{Actions as A, NodeId};
        crate::on_test_cx(|| {
            let mut cx = cx();
            cx.init_cx_os();
            let mut root = view(&mut cx, script! {
                use mod.prelude.widgets.*
                View{ width: 150 height: 20 flow: Right
                    Tip{ text: "first" Button{ text: "1" width: 50 height: 20 } }
                    Tip{ text: "second" Button{ text: "2" width: 50 height: 20 } }
                    View{ width: 50 height: 20 }
                }
            });
            let mut layer = tip_layer(&mut cx);
            let mut target = Target::new(&mut cx, dvec2(150.0, 20.0));
            target.draw(&mut cx, &mut root);
            let first_tip = at(&root, &[0]);
            let first = at(&root, &[0, 0]);
            let second = at(&root, &[1, 0]);
            let bare = at(&root, &[2]);
            let over = mouse_move(middle(&cx, &first));
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &over).as_deref(), Some("first"));
            for other in [&bare, &second] {
                let req = a11y_req(NodeId::widget(other.widget_uid().0), A::PRESS);
                let actions = deliver_actions(&mut cx, &mut root, &mut layer, &req);
                assert!(tip_reports(&actions).is_empty(), "a press elsewhere emitted a tip action");
                let actions = settle_focus_actions(&mut cx, &mut root, &mut layer);
                assert!(tip_reports(&actions).is_empty(), "focus from a press elsewhere emitted a tip action");
                let tip = first_tip.borrow::<Tip>().unwrap();
                assert!(tip.hovered && !tip.spent && !tip.pressed);
                assert_eq!(held(&layer).as_deref(), Some("first"));
            }
            assert!(cx.has_key_focus(second.area()));
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &Event::ClearHover), None);
            let req = a11y_req(NodeId::widget(second.widget_uid().0), A::PRESS);
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &req), None);
            assert_eq!(focus(&mut cx, &mut root, &mut layer, first.area()).as_deref(), Some("first"));
        });
    }

    #[test]
    fn focus_leaving_while_text_is_empty_clears_press_for_later_focus() {
        use a11y_tree::{Actions as A, NodeId};
        crate::on_test_cx(|| {
            let mut cx = cx();
            cx.init_cx_os();
            let mut root = view(&mut cx, script! {
                use mod.prelude.widgets.*
                View{ width: 150 height: 20 flow: Right
                    first_tip := Tip{ text: "first" Button{ text: "1" width: 50 height: 20 } }
                    second_tip := Tip{ text: "second" Button{ text: "2" width: 50 height: 20 } }
                }
            });
            let mut layer = tip_layer(&mut cx);
            let mut target = Target::new(&mut cx, dvec2(150.0, 20.0));
            target.draw(&mut cx, &mut root);
            let first_tip = root.tip(&cx, ids!(first_tip));
            let second_tip = at(&root, &[1]).widget_uid();
            let first = at(&root, &[0, 0]);
            let second = at(&root, &[1, 0]);
            let over_first = middle(&cx, &first);
            let away = dvec2(140.0, 10.0);

            // The text empties before the accessibility press hands the button focus.
            let press = a11y_req(NodeId::widget(first.widget_uid().0), A::PRESS);
            let actions = deliver_actions(&mut cx, &mut root, &mut layer, &press);
            assert!(tip_reports(&actions).is_empty(), "pressing the idle button emitted a tip action");
            assert!(first_tip.borrow().unwrap().pressed, "the tip missed its button's accessibility press");
            assert_eq!(held(&layer), None, "the layer held a tip after the accessibility press");

            first_tip.set_text(&mut cx, "");
            let actions = settle_focus_actions(&mut cx, &mut root, &mut layer);
            assert!(cx.has_key_focus(first.area()), "the accessibility press did not focus the first button");
            assert!(tip_reports(&actions).is_empty(), "press-driven focus emitted an empty tip action");
            assert_eq!(held(&layer), None, "press-driven focus left a tip in the layer");
            assert!(first_tip.borrow().unwrap().pressed, "the press was cleared while its button still had focus");
            assert!(!first_tip.borrow().unwrap().focused, "the empty tip recorded a focus to report");

            let actions = deliver_actions(&mut cx, &mut root, &mut layer, &mouse_move(over_first));
            assert!(tip_reports(&actions).is_empty(), "hovering the empty tip emitted a tip action");
            assert_eq!(held(&layer), None, "hovering the empty tip left a tip in the layer");
            assert!(!first_tip.borrow().unwrap().hovered, "the empty tip recorded a hover to report");

            cx.set_key_focus(second.area());
            let actions = settle_focus_actions(&mut cx, &mut root, &mut layer);
            assert!(matches!(tip_reports(&actions).as_slice(),
                [(uid, TipAction::HoverInWith(request))] if *uid == second_tip && request.text == "second"),
                "moving focus should emit only the second tip's hover-in");
            assert_eq!(held(&layer).as_deref(), Some("second"), "the layer lost the newly focused button's tip");
            assert!(!first_tip.borrow().unwrap().pressed, "focus leaving the empty tip stranded the accessibility press");

            first_tip.set_text(&mut cx, "first");
            let draw_actions = cx.capture_actions(|cx| target.draw(cx, &mut root));
            assert!(tip_reports(&draw_actions).is_empty(), "restoring text after the accessibility press emitted a draw-time tip action");
            assert_eq!(focus(&mut cx, &mut root, &mut layer, first.area()).as_deref(), Some("first"),
                "the old accessibility press suppressed returning programmatic focus");

            // The mouse press hands over focus before the text empties.
            assert_eq!(focus(&mut cx, &mut root, &mut layer, Area::Empty), None, "clearing focus left the first tip up");
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &mouse_move(over_first)).as_deref(), Some("first"),
                "hovering before the mouse press failed to raise the first tip");
            let down = Event::MouseDown(MouseDownEvent {
                abs: over_first,
                button: MouseButton::PRIMARY,
                window_id: WindowId(1, 1),
                modifiers: KeyModifiers::default(),
                handled: std::cell::Cell::new(Area::Empty),
                time: 0.0,
            });
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &down), None, "the mouse press left the hovered tip up");
            assert!(first_tip.borrow().unwrap().pressed, "the tip missed its button's mouse press");
            assert!(first_tip.borrow().unwrap().spent, "the mouse press did not spend the hover");
            assert_eq!(settle_focus(&mut cx, &mut root, &mut layer), None, "focus from the mouse press raised the tip");
            assert!(!first_tip.borrow().unwrap().focused, "mouse-driven focus suppressed by press must not record focused");
            assert!(first_tip.borrow().unwrap().pressed, "settling mouse-driven focus cleared its press");

            first_tip.set_text(&mut cx, "");
            deliver(&mut cx, &mut root, &mut layer, &mouse_move(away));
            assert!(!first_tip.borrow().unwrap().spent, "the hover stayed spent after the pointer left the empty tip");
            assert!(first_tip.borrow().unwrap().pressed, "the pointer leaving cleared the press before focus left");
            cx.set_key_focus(Area::Empty);
            let actions = settle_focus_actions(&mut cx, &mut root, &mut layer);
            assert!(tip_reports(&actions).is_empty(), "losing focus while empty emitted another tip action");
            assert!(!first_tip.borrow().unwrap().pressed, "focus leaving the empty tip stranded the mouse press");

            first_tip.set_text(&mut cx, "first");
            let draw_actions = cx.capture_actions(|cx| target.draw(cx, &mut root));
            assert!(tip_reports(&draw_actions).is_empty(), "restoring text after the mouse press emitted a draw-time tip action");
            assert_eq!(focus(&mut cx, &mut root, &mut layer, first.area()).as_deref(), Some("first"),
                "the old mouse press suppressed returning programmatic focus");
            assert_eq!(focus(&mut cx, &mut root, &mut layer, Area::Empty), None, "the restored tip stayed up after focus left");
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &mouse_move(over_first)).as_deref(), Some("first"),
                "the old mouse press suppressed direct hover after text was restored");
        });
    }

    #[test]
    fn press_suppression_never_pops_blocks_focus_refresh_or_strands_without_focus() {
        use a11y_tree::{Actions as A, NodeId};
        crate::on_test_cx(|| {
            let mut cx = cx();
            cx.init_cx_os();
            let mut root = view(&mut cx, script! {
                use mod.prelude.widgets.*
                View{ width: 300 height: 20 flow: Right
                    a_tip := Tip{ text: "alpha" Button{ text: "a" width: 50 height: 20 } }
                    b_tip := Tip{ text: "beta" Button{ text: "b" width: 50 height: 20 } }
                    no_focus_tip := Tip{ text: "no focus" Button{ text: "n" width: 50 height: 20 grab_key_focus: false } }
                    disabled_tip := Tip{ text: "disabled" Button{ text: "d" width: 50 height: 20 enabled: false } }
                    check_tip := Tip{ text: "check" CheckBox{ text: "c" width: 50 height: 20 } }
                }
            });
            let mut layer = tip_layer(&mut cx);
            let mut target = Target::new(&mut cx, dvec2(300.0, 20.0));
            target.draw(&mut cx, &mut root);
            let a_tip = root.tip(&cx, ids!(a_tip));
            let b_tip = root.tip(&cx, ids!(b_tip));
            let no_focus_tip = root.tip(&cx, ids!(no_focus_tip));
            let disabled_tip = root.tip(&cx, ids!(disabled_tip));
            let check_tip = root.tip(&cx, ids!(check_tip));
            let a_tip_uid = a_tip.borrow().unwrap().widget_uid();
            let check_tip_uid = check_tip.borrow().unwrap().widget_uid();
            let a = at(&root, &[0, 0]);
            let b = at(&root, &[1, 0]);
            let no_focus = at(&root, &[2, 0]);
            let disabled = at(&root, &[3, 0]);
            let check = at(&root, &[4, 0]);
            let over_a = middle(&cx, &a);
            let over_b = middle(&cx, &b);
            let over_check = middle(&cx, &check);
            let away = dvec2(280.0, 10.0);

            // #3: clearing the press later must not revive a suppressed focus tip.
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &mouse_move(over_a)).as_deref(), Some("alpha"),
                "#3: hovering alpha should raise its tip");
            let down = mouse_down(over_a, MouseButton::PRIMARY);
            let actions = deliver_actions(&mut cx, &mut root, &mut layer, &down);
            assert_eq!(tip_reports(&actions), [(a_tip_uid, TipAction::HoverOut)], "#3: pressing alpha should only drop its tip");
            assert_eq!(held(&layer), None, "#3: the layer kept alpha after the press");
            assert!(a_tip.borrow().unwrap().pressed, "#3: alpha missed its press");
            assert!(a_tip.borrow().unwrap().spent, "#3: pressing alpha should spend its hover");
            let actions = settle_focus_actions(&mut cx, &mut root, &mut layer);
            assert!(cx.has_key_focus(a.area()), "#3: the press should focus alpha");
            assert!(tip_reports(&actions).is_empty(), "#3: press-driven focus emitted a tip action");
            assert_eq!(held(&layer), None, "#3: press-driven focus raised alpha");
            assert!(!a_tip.borrow().unwrap().focused, "#3: suppressed focus was recorded as a raised tip");
            assert!(a_tip.borrow().unwrap().pressed, "#3: settling focus cleared the press");
            deliver(&mut cx, &mut root, &mut layer, &mouse_up(over_a, MouseButton::PRIMARY));
            down.unhandle(&mut cx, &a.area());
            assert!(a_tip.borrow().unwrap().pressed, "#3: releasing the focused button cleared the press");
            assert!(!a_tip.borrow().unwrap().focused, "#3: release recorded suppressed focus");
            deliver(&mut cx, &mut root, &mut layer, &mouse_move(away));
            assert!(!a_tip.borrow().unwrap().spent, "#3: leaving alpha should clear spent hover");
            let shift = Event::KeyDown(KeyEvent { key_code: KeyCode::Shift, ..Default::default() });
            deliver(&mut cx, &mut root, &mut layer, &shift);
            assert!(!a_tip.borrow().unwrap().pressed, "#3: Shift should clear the press");
            assert!(!a_tip.borrow().unwrap().focused, "#3: Shift recorded previously suppressed focus");
            assert_eq!(held(&layer), None, "#3: Shift raised a suppressed tip");
            a_tip.set_text(&mut cx, "alpha updated");
            let draw_actions = cx.capture_actions(|cx| target.draw(cx, &mut root));
            assert!(tip_reports(&draw_actions).is_empty(), "#3: updating a suppressed tip emitted a draw-time action");
            assert_eq!(held(&layer), None, "#3: the layer held alpha after the draw");
            cx.set_key_focus(Area::Empty);
            let actions = settle_focus_actions(&mut cx, &mut root, &mut layer);
            assert!(tip_reports(&actions).is_empty(), "#3: losing suppressed focus emitted an unmatched tip action");
            a_tip.set_text(&mut cx, "alpha");

            // #4: return by keyboard with the pointer still resting on the button.
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &mouse_move(over_a)).as_deref(), Some("alpha"),
                "#4: hovering alpha again should show its restored text");
            let down = mouse_down(over_a, MouseButton::PRIMARY);
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &down), None, "#4: the press left alpha up");
            assert!(a_tip.borrow().unwrap().spent, "#4: the press should spend alpha's hover");
            assert!(a_tip.borrow().unwrap().pressed, "#4: alpha missed the second press");
            assert_eq!(settle_focus(&mut cx, &mut root, &mut layer), None, "#4: settling the press raised alpha");
            deliver(&mut cx, &mut root, &mut layer, &mouse_up(over_a, MouseButton::PRIMARY));
            down.unhandle(&mut cx, &a.area());
            assert!(a_tip.borrow().unwrap().spent, "#4: releasing in place cleared spent hover");
            let tab = KeyEvent { key_code: KeyCode::Tab, ..Default::default() };
            deliver(&mut cx, &mut root, &mut layer, &Event::KeyDown(tab));
            assert!(!a_tip.borrow().unwrap().pressed, "#4: Tab should clear the press");
            assert!(a_tip.borrow().unwrap().spent, "#4: Tab should preserve spent hover");
            assert_eq!(focus(&mut cx, &mut root, &mut layer, b.area()).as_deref(), Some("beta"), "#4: Tab missed beta's tip");
            let back = Event::KeyDown(KeyEvent { modifiers: KeyModifiers { shift: true, ..Default::default() }, ..tab });
            deliver(&mut cx, &mut root, &mut layer, &back);
            assert_eq!(focus(&mut cx, &mut root, &mut layer, a.area()).as_deref(), Some("alpha"), "#4: Shift+Tab missed alpha's tip");
            assert!(a_tip.borrow().unwrap().focused, "#4: keyboard focus should record a raised tip");
            assert!(a_tip.borrow().unwrap().spent, "#4: returning by keyboard should preserve spent hover");
            layer.show_pending(&mut cx);
            assert_eq!(layer.showing.as_ref().map(|t| t.text.as_str()), Some("alpha"), "#4: the layer should show alpha before refresh");
            a_tip.set_text(&mut cx, "alpha live");
            let draw_actions = cx.capture_actions(|cx| target.draw(cx, &mut root));
            let draw_reports = tip_reports(&draw_actions);
            layer.handle_event(&mut cx, &Event::Actions(draw_actions), &mut Scope::empty());
            assert!(matches!(draw_reports.as_slice(),
                [(uid, TipAction::HoverInWith(r))] if *uid == a_tip_uid && r.text == "alpha live"),
                "#4: the draw should report alpha's updated focus tip exactly once");
            assert_eq!(layer.showing.as_ref().map(|t| t.text.as_str()), Some("alpha live"), "#4: the visible tip kept its old text");
            deliver(&mut cx, &mut root, &mut layer, &mouse_move(away));
            assert!(!a_tip.borrow().unwrap().spent, "#4: leaving the button should clear spent hover");
            assert_eq!(focus(&mut cx, &mut root, &mut layer, Area::Empty), None, "#4: clearing focus left alpha up");

            // #2: presses that end without requesting focus must allow later programmatic focus.
            let over_no_focus = middle(&cx, &no_focus);
            let down = mouse_down(over_no_focus, MouseButton::PRIMARY);
            deliver(&mut cx, &mut root, &mut layer, &down);
            assert!(no_focus_tip.borrow().unwrap().pressed, "#2: the non-focusing button missed its press");
            assert_eq!(settle_focus(&mut cx, &mut root, &mut layer), None, "#2: pressing the non-focusing button raised a tip");
            assert!(!cx.has_key_focus(no_focus.area()), "#2: the button took focus despite grab_key_focus being false");
            deliver(&mut cx, &mut root, &mut layer, &mouse_up(over_no_focus, MouseButton::PRIMARY));
            down.unhandle(&mut cx, &no_focus.area());
            assert!(!no_focus_tip.borrow().unwrap().pressed, "#2: release on the non-focusing button stranded the press");
            assert_eq!(focus(&mut cx, &mut root, &mut layer, no_focus.area()).as_deref(), Some("no focus"),
                "#2: programmatic focus after the non-focusing press missed its tip");
            assert_eq!(focus(&mut cx, &mut root, &mut layer, Area::Empty), None, "#2: clearing focus left the non-focusing button's tip up");

            for (control, tip, button, release, text, case) in [
                (&disabled, &disabled_tip, MouseButton::PRIMARY, middle(&cx, &disabled), "disabled", "disabled button"),
                (&b, &b_tip, MouseButton::SECONDARY, over_b, "beta", "secondary click"),
                (&check, &check_tip, MouseButton::PRIMARY, away, "check", "checkbox drag-off"),
            ] {
                let down = mouse_down(middle(&cx, control), button);
                deliver(&mut cx, &mut root, &mut layer, &down);
                assert!(tip.borrow().unwrap().pressed, "#2: {case} missed the press");
                deliver(&mut cx, &mut root, &mut layer, &mouse_up(release, button));
                down.unhandle(&mut cx, &control.area());
                assert!(!tip.borrow().unwrap().pressed, "#2: {case} stranded the press on release");
                assert_eq!(focus(&mut cx, &mut root, &mut layer, control.area()).as_deref(), Some(text),
                    "#2: {case} suppressed later programmatic focus");
                assert_eq!(focus(&mut cx, &mut root, &mut layer, Area::Empty), None, "#2: {case} left a tip after focus moved away");
            }

            let down = mouse_down(over_check, MouseButton::PRIMARY);
            deliver(&mut cx, &mut root, &mut layer, &down);
            assert!(check_tip.borrow().unwrap().pressed, "#2: the checkbox missed the click inside");
            assert!(!cx.has_key_focus(check.area()), "#2: the checkbox should defer focus to release");
            deliver(&mut cx, &mut root, &mut layer, &mouse_up(over_check, MouseButton::PRIMARY));
            down.unhandle(&mut cx, &check.area());
            assert_eq!(cx.next_key_focus(), check.area(), "#2: releasing inside should queue checkbox focus");
            assert!(check_tip.borrow().unwrap().pressed, "#2: release cleared the press while checkbox focus was pending");
            let actions = settle_focus_actions(&mut cx, &mut root, &mut layer);
            assert!(cx.has_key_focus(check.area()), "#2: the queued checkbox focus did not settle");
            assert!(tip_reports(&actions).is_empty(), "#2: settling deferred focus emitted a tip action");
            assert_eq!(held(&layer), None, "#2: deferred focus raised the checkbox tip");
            assert!(!check_tip.borrow().unwrap().focused, "#2: the checkbox recorded suppressed focus");
            assert_eq!(focus(&mut cx, &mut root, &mut layer, Area::Empty), None, "#2: leaving the checkbox left a tip up");
            assert!(!check_tip.borrow().unwrap().pressed, "#2: leaving the checkbox stranded the press");

            for (state, abs) in [(TouchState::Start, over_b), (TouchState::Stop, away)] {
                let touch = TouchUpdateEvent {
                    time: 0.0,
                    window_id: WindowId(1, 1),
                    modifiers: KeyModifiers::default(),
                    touches: vec![TouchPoint {
                        state, abs, time: 0.0, uid: 1, rotation_angle: 0.0, force: 1.0,
                        radius: dvec2(1.0, 1.0),
                        handled: std::cell::Cell::new(Area::Empty),
                        sweep_lock: std::cell::Cell::new(Area::Empty),
                    }],
                };
                let event = Event::TouchUpdate(touch);
                deliver(&mut cx, &mut root, &mut layer, &event);
                if state == TouchState::Start {
                    assert!(b_tip.borrow().unwrap().pressed, "#2: the touch did not press beta");
                    assert_eq!(b_tip.borrow().unwrap().finger, Some(1), "#2: beta missed the touching finger");
                } else if let Event::TouchUpdate(touch) = &event {
                    cx.fingers.process_touch_update_end(&touch.touches);
                }
            }
            assert_eq!(b_tip.borrow().unwrap().finger, None, "#2: touch drag-off kept the finger");
            assert!(!b_tip.borrow().unwrap().pressed, "#2: touch drag-off stranded the press");
            assert!(!cx.has_key_focus(b.area()), "#2: touch drag-off gave beta focus");
            assert_eq!(focus(&mut cx, &mut root, &mut layer, b.area()).as_deref(), Some("beta"),
                "#2: touch drag-off suppressed later programmatic focus");
            assert_eq!(focus(&mut cx, &mut root, &mut layer, Area::Empty), None, "#2: clearing focus after touch left beta up");

            for (control, tip, text) in [(&no_focus, &no_focus_tip, "no focus"), (&disabled, &disabled_tip, "disabled")] {
                let press = a11y_req(NodeId::widget(control.widget_uid().0), A::PRESS);
                deliver(&mut cx, &mut root, &mut layer, &press);
                assert!(!tip.borrow().unwrap().pressed, "#2: accessibility press on {text} stranded the press");
                assert_eq!(focus(&mut cx, &mut root, &mut layer, control.area()).as_deref(), Some(text),
                    "#2: accessibility press on {text} suppressed later programmatic focus");
                assert_eq!(focus(&mut cx, &mut root, &mut layer, Area::Empty), None, "#2: {text} stayed up after focus left");
            }
            deliver(&mut cx, &mut root, &mut layer, &mouse_move(away));
            assert!(!check_tip.borrow().unwrap().spent, "#2: moving away should clear spent checkbox hover");
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &mouse_move(over_check)).as_deref(), Some("check"),
                "#2: hovering the checkbox should raise its tip before the accessibility toggle");
            let toggle = a11y_req(NodeId::widget(check.widget_uid().0), A::TOGGLE);
            let actions = deliver_actions(&mut cx, &mut root, &mut layer, &toggle);
            assert_eq!(tip_reports(&actions), [(check_tip_uid, TipAction::HoverOut)], "#2: toggle should only drop the checkbox tip");
            assert_eq!(held(&layer), None, "#2: toggle left the checkbox tip up");
            assert!(check_tip.borrow().unwrap().spent, "#2: toggle should spend the hovered checkbox tip");
            assert!(!check_tip.borrow().unwrap().pressed, "#2: the unfocused toggle stranded the press");
            assert_eq!(focus(&mut cx, &mut root, &mut layer, check.area()).as_deref(), Some("check"),
                "#2: toggle suppressed later programmatic checkbox focus");
        });
    }

    #[test]
    fn cancelled_touch_and_hidden_tip_never_strand_or_raise_tips() {
        use a11y_tree::{Actions as A, NodeId};
        crate::on_test_cx(|| {
            let mut cx = cx();
            cx.init_cx_os();
            let mut root = view(&mut cx, script! {
                use mod.prelude.widgets.*
                View{ width: 200 height: 20 flow: Right
                    a_tip := Tip{ text: "alpha" Button{ text: "a" width: 50 height: 20 } }
                    b_tip := Tip{ text: "beta" Button{ text: "b" width: 50 height: 20 } }
                    empty_tip := Tip{ text: "" Button{ text: "e" width: 50 height: 20 } }
                }
            });
            let mut layer = tip_layer(&mut cx);
            let mut target = Target::new(&mut cx, dvec2(200.0, 20.0));
            target.draw(&mut cx, &mut root);
            let a_tip = root.tip(&cx, ids!(a_tip));
            let b_tip = root.tip(&cx, ids!(b_tip));
            let empty_tip = root.tip(&cx, ids!(empty_tip));
            let a_tip_uid = a_tip.borrow().unwrap().widget_uid();
            let b_tip_uid = b_tip.borrow().unwrap().widget_uid();
            let a = at(&root, &[0, 0]);
            let b = at(&root, &[1, 0]);
            let empty_btn = at(&root, &[2, 0]);
            let over_a = middle(&cx, &a);
            let over_b = middle(&cx, &b);
            let over_empty = middle(&cx, &empty_btn);
            let away = dvec2(180.0, 10.0);
            let window_id = WindowId(1, 1);
            let touch = |uid, state, abs| {
                let time = if state == TouchState::Start { 0.0 } else { 0.6 };
                Event::TouchUpdate(TouchUpdateEvent {
                    window_id,
                    time,
                    modifiers: KeyModifiers::default(),
                    touches: vec![TouchPoint {
                        uid, state, abs, time, rotation_angle: 0.0, force: 1.0,
                        radius: dvec2(1.0, 1.0),
                        handled: std::cell::Cell::new(Area::Empty),
                        sweep_lock: std::cell::Cell::new(Area::Empty),
                    }],
                })
            };
            let end_touch = |cx: &mut Cx, event: &Event| {
                let Event::TouchUpdate(update) = event else { unreachable!() };
                cx.fingers.process_touch_update_end(&update.touches);
            };
            let long_press = |uid, abs| Event::LongPress(LongPressEvent { window_id, uid, abs, time: 0.5 });

            // #1a: the host delivers both a cancelled touch and a finger cancellation.
            let start = touch(1, TouchState::Start, over_a);
            assert_eq!(deliver(&mut cx, &mut root, &mut layer, &start), None, "#1a: touch start raised alpha");
            assert!(a_tip.borrow().unwrap().pressed, "#1a: alpha missed the touch press");
            assert_eq!(a_tip.borrow().unwrap().finger, Some(1), "#1a: alpha missed the touching finger");
            assert!(!a_tip.borrow().unwrap().long_pressed, "#1a: touch start recorded a long press");
            let raised = deliver(&mut cx, &mut root, &mut layer, &long_press(1, over_a));
            assert_eq!(raised.as_deref(), Some("alpha"), "#1a: long press missed alpha's tip");
            assert_eq!(layer.showing.as_ref().map(|t| t.text.as_str()), Some("alpha"), "#1a: long press should show alpha immediately");
            assert!(a_tip.borrow().unwrap().long_pressed, "#1a: alpha missed its long press");
            let cancel = touch(1, TouchState::Cancel, over_a);
            let actions = deliver_actions(&mut cx, &mut root, &mut layer, &cancel);
            assert_eq!(tip_reports(&actions), [(a_tip_uid, TipAction::HoverOut)], "#1a: touch cancel should drop only alpha, exactly once");
            assert_eq!(held(&layer), None, "#1a: touch cancel left alpha up");
            assert_eq!(a_tip.borrow().unwrap().finger, None, "#1a: touch cancel kept the finger");
            assert!(!a_tip.borrow().unwrap().long_pressed, "#1a: touch cancel kept the long press");
            assert!(!a_tip.borrow().unwrap().pressed, "#1a: touch cancel stranded the press");
            let paired_cancel = Event::FingerCancel(FingerCancelEvent {
                window_id, digit_id: live_id_num!(touch, 1).into(), device: DigitDevice::Touch { uid: 1 },
                abs: over_a, time: 0.6, modifiers: KeyModifiers::default(),
            });
            let actions = deliver_actions(&mut cx, &mut root, &mut layer, &paired_cancel);
            assert!(tip_reports(&actions).is_empty(), "#1a: the paired finger cancel emitted a second tip action");
            end_touch(&mut cx, &cancel);
            assert_eq!(focus(&mut cx, &mut root, &mut layer, a.area()).as_deref(), Some("alpha"), "#1a: touch cancel suppressed later focus");
            assert_eq!(focus(&mut cx, &mut root, &mut layer, Area::Empty), None, "#1a: clearing focus left alpha up");

            // #1b: the gesture claim identifies the captured touch by digit, then beta reuses its UID.
            deliver(&mut cx, &mut root, &mut layer, &touch(1, TouchState::Start, over_a));
            assert!(a_tip.borrow().unwrap().pressed, "#1b: alpha missed the press before the claim");
            assert_eq!(a_tip.borrow().unwrap().finger, Some(1), "#1b: alpha missed the finger before the claim");
            let raised = deliver(&mut cx, &mut root, &mut layer, &long_press(1, over_a));
            assert_eq!(raised.as_deref(), Some("alpha"), "#1b: long press missed alpha before the claim");
            assert!(a_tip.borrow().unwrap().long_pressed, "#1b: alpha missed the long press before the claim");
            cx.fingers.cancel_digit_except(live_id_num!(touch, 1).into(), Area::Empty);
            let cancels = cx.fingers.take_pending_cancels(0.6);
            assert_eq!(cancels.len(), 1, "#1b: the claim should queue exactly one cancellation");
            assert!(matches!(cancels[0].device, DigitDevice::Touch { uid: 0 }), "#1b: a claim's cancel reports the touch device with uid 0");
            let actions = deliver_actions(&mut cx, &mut root, &mut layer, &Event::FingerCancel(cancels[0].clone()));
            assert_eq!(tip_reports(&actions), [(a_tip_uid, TipAction::HoverOut)], "#1b: the claim should drop only alpha, exactly once");
            assert_eq!(held(&layer), None, "#1b: the claim left alpha up");
            assert_eq!(a_tip.borrow().unwrap().finger, None, "#1b: the claim kept the captured finger");
            assert!(!a_tip.borrow().unwrap().long_pressed, "#1b: the claim kept the long press");
            assert!(!a_tip.borrow().unwrap().pressed, "#1b: the claim stranded the press");
            end_touch(&mut cx, &touch(1, TouchState::Stop, over_a));
            deliver(&mut cx, &mut root, &mut layer, &touch(1, TouchState::Start, over_b));
            let actions = deliver_actions(&mut cx, &mut root, &mut layer, &long_press(1, over_b));
            assert!(matches!(tip_reports(&actions).as_slice(),
                [(uid, TipAction::HoverInWith(r))] if *uid == b_tip_uid && r.text == "beta"),
                "#1b: long pressing with the reused finger should raise only beta");
            assert_eq!(held(&layer).as_deref(), Some("beta"), "#1b: the layer missed beta for the reused finger");
            let stop = touch(1, TouchState::Stop, away);
            deliver(&mut cx, &mut root, &mut layer, &stop);
            end_touch(&mut cx, &stop);
            assert_eq!(held(&layer), None, "#1b: lifting the reused finger left beta up");
            assert_eq!(b_tip.borrow().unwrap().finger, None, "#1b: beta kept the reused finger after lift");
            assert!(!b_tip.borrow().unwrap().pressed, "#1b: beta kept the press after lift");
            assert_eq!(focus(&mut cx, &mut root, &mut layer, a.area()).as_deref(), Some("alpha"), "#1b: the claim suppressed later alpha focus");
            assert_eq!(focus(&mut cx, &mut root, &mut layer, Area::Empty), None, "#1b: clearing focus left alpha up");

            // #1c: a hosted mouse cancellation ends the secondary press without a mouse-up.
            deliver(&mut cx, &mut root, &mut layer, &mouse_down(over_b, MouseButton::SECONDARY));
            assert!(b_tip.borrow().unwrap().pressed, "#1c: beta missed the secondary press");
            assert_eq!(b_tip.borrow().unwrap().finger, None, "#1c: beta recorded a touch finger for the mouse");
            cx.fingers.cancel_digit(id!(mouse).into());
            let mouse_cancel = Event::FingerCancel(FingerCancelEvent {
                window_id, digit_id: id!(mouse).into(), device: DigitDevice::Mouse { button: MouseButton::SECONDARY },
                abs: over_b, time: 0.6, modifiers: KeyModifiers::default(),
            });
            deliver(&mut cx, &mut root, &mut layer, &mouse_cancel);
            assert!(!b_tip.borrow().unwrap().pressed, "#1c: mouse cancel stranded the secondary press");
            assert_eq!(focus(&mut cx, &mut root, &mut layer, b.area()).as_deref(), Some("beta"), "#1c: mouse cancel suppressed later focus");
            assert_eq!(focus(&mut cx, &mut root, &mut layer, Area::Empty), None, "#1c: clearing focus left beta up");

            // #1d: a long-press tip whose text empties still needs exactly one dismissal.
            deliver(&mut cx, &mut root, &mut layer, &touch(2, TouchState::Start, over_a));
            let raised = deliver(&mut cx, &mut root, &mut layer, &long_press(2, over_a));
            assert_eq!(raised.as_deref(), Some("alpha"), "#1d: long press missed alpha before the text emptied");
            assert!(a_tip.borrow().unwrap().long_pressed, "#1d: alpha missed the long press before the text emptied");
            a_tip.set_text(&mut cx, "");
            let stop = touch(2, TouchState::Stop, away);
            let actions = deliver_actions(&mut cx, &mut root, &mut layer, &stop);
            end_touch(&mut cx, &stop);
            assert_eq!(tip_reports(&actions), [(a_tip_uid, TipAction::HoverOut)], "#1d: lift should drop the emptied tip exactly once");
            assert_eq!(held(&layer), None, "#1d: lift left the emptied tip up");
            assert_eq!(a_tip.borrow().unwrap().finger, None, "#1d: the emptied tip kept the finger");
            assert!(!a_tip.borrow().unwrap().long_pressed, "#1d: the emptied tip kept the long press");
            assert!(!a_tip.borrow().unwrap().pressed, "#1d: the emptied tip kept the press");
            a_tip.set_text(&mut cx, "alpha");

            // #5a: hiding an empty tip with a finger down clears the finger silently.
            deliver(&mut cx, &mut root, &mut layer, &touch(3, TouchState::Start, over_empty));
            assert_eq!(empty_tip.borrow().unwrap().finger, Some(3), "#5a: the empty tip missed the touching finger");
            assert!(empty_tip.borrow().unwrap().pressed, "#5a: the empty tip missed the press");
            assert!(!empty_tip.borrow().unwrap().long_pressed, "#5a: the empty tip recorded a long press");
            let actions = cx.capture_actions(|cx| at(&root, &[2]).set_visible(cx, false));
            assert!(tip_reports(&actions).is_empty(), "#5a: hiding an empty tip emitted a tip action");
            assert_eq!(empty_tip.borrow().unwrap().finger, None, "#5a: hiding the empty tip kept the finger");
            assert!(!empty_tip.borrow().unwrap().pressed, "#5a: hiding the empty tip kept the press");
            end_touch(&mut cx, &touch(3, TouchState::Stop, over_empty));
            at(&root, &[2]).set_visible(&mut cx, true);

            let press = a11y_req(NodeId::widget(a.widget_uid().0), A::PRESS);
            at(&root, &[0]).set_visible(&mut cx, false);
            cx.set_key_focus(a.area());
            let actions = settle_focus_actions(&mut cx, &mut root, &mut layer);
            assert!(tip_reports(&actions).is_empty(), "#5a: focusing the hidden wrapper emitted a tip action");
            assert_eq!(held(&layer), None, "#5a: focus raised the hidden wrapper's tip");
            assert!(!a_tip.borrow().unwrap().focused, "#5a: the hidden wrapper recorded focus");
            assert!(!a_tip.borrow().unwrap().pressed, "#5a: the hidden wrapper recorded a press on focus");
            focus(&mut cx, &mut root, &mut layer, Area::Empty);
            let actions = deliver_actions(&mut cx, &mut root, &mut layer, &press);
            assert!(tip_reports(&actions).is_empty(), "#5a: accessibility press on the hidden wrapper emitted a tip action");
            assert!(!a_tip.borrow().unwrap().pressed, "#5a: the hidden wrapper recorded the accessibility press");
            assert!(!a_tip.borrow().unwrap().focused, "#5a: the hidden wrapper recorded focus on the accessibility press");
            let actions = settle_focus_actions(&mut cx, &mut root, &mut layer);
            assert!(tip_reports(&actions).is_empty(), "#5a: settling the hidden wrapper's accessibility press emitted a tip action");
            assert_eq!(held(&layer), None, "#5a: the hidden wrapper raised a tip after the accessibility press");
            assert!(!a_tip.borrow().unwrap().focused, "#5a: the hidden wrapper recorded focus after the accessibility press");
            focus(&mut cx, &mut root, &mut layer, Area::Empty);
            at(&root, &[0]).set_visible(&mut cx, true);

            // #5b: the wrapper stays visible while only its child hides, with the last drawn rect intact.
            a.set_visible(&mut cx, false);
            let stale_hover = mouse_move(middle(&cx, &a));
            let actions = deliver_actions(&mut cx, &mut root, &mut layer, &stale_hover);
            assert!(tip_reports(&actions).is_empty(), "#5b: hovering the hidden child's rect emitted a tip action");
            assert_eq!(held(&layer), None, "#5b: hovering the hidden child's rect raised a tip");
            assert!(!a_tip.borrow().unwrap().hovered, "#5b: the wrapper recorded hover on its hidden child");
            cx.set_key_focus(a.area());
            let actions = settle_focus_actions(&mut cx, &mut root, &mut layer);
            assert!(tip_reports(&actions).is_empty(), "#5b: focusing the hidden child emitted a tip action");
            assert_eq!(held(&layer), None, "#5b: focusing the hidden child raised a tip");
            assert!(!a_tip.borrow().unwrap().focused, "#5b: the wrapper recorded focus on its hidden child");
            focus(&mut cx, &mut root, &mut layer, Area::Empty);
            let actions = deliver_actions(&mut cx, &mut root, &mut layer, &press);
            assert!(tip_reports(&actions).is_empty(), "#5b: accessibility press on the hidden child emitted a tip action");
            assert!(!a_tip.borrow().unwrap().pressed, "#5b: the wrapper recorded the hidden child's accessibility press");
            assert!(!a_tip.borrow().unwrap().focused, "#5b: the wrapper recorded focus on the hidden child's accessibility press");
            let actions = settle_focus_actions(&mut cx, &mut root, &mut layer);
            assert!(tip_reports(&actions).is_empty(), "#5b: settling the hidden child's accessibility press emitted a tip action");
            assert_eq!(held(&layer), None, "#5b: the hidden child raised a tip after the accessibility press");
            assert!(!a_tip.borrow().unwrap().focused, "#5b: the wrapper recorded focus after the hidden child's accessibility press");
            focus(&mut cx, &mut root, &mut layer, Area::Empty);
            a.set_visible(&mut cx, true);
            assert_eq!(focus(&mut cx, &mut root, &mut layer, a.area()).as_deref(), Some("alpha"), "#5b: showing the child should restore its focus tip");
        });
    }

    fn r(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect {
            pos: dvec2(x, y),
            size: dvec2(w, h),
        }
    }

    /// Hang a bubble with a pointer off `anchor` in an 800x600 pass, and
    /// give back where it went, the side it took, and its pointer's point,
    /// window-absolute.
    fn hang(anchor: Rect, size: DVec2, place: TipPlace) -> (Rect, Side, DVec2) {
        let (placed, pointer) = hang_bubble(anchor, size, dvec2(800.0, 600.0), place, true);
        (placed.rect, placed.side, placed.rect.pos + pointer.unwrap().tip)
    }

    #[test]
    fn tip_pointer_aims_at_the_control_from_below_and_above() {
        crate::on_test_cx(|| {
        let anchor = r(300.0, 100.0, 80.0, 24.0);
        let (_, side, point) = hang(anchor, dvec2(120.0, 24.0), TipPlace::Bottom);
        assert_eq!(side, Side::Bottom);
        assert_eq!(point, dvec2(340.0, 124.0 + TIP_GAP - TIP_ARROW + 0.5));
        let (_, side, point) = hang(anchor, dvec2(120.0, 24.0), TipPlace::Top);
        assert_eq!(side, Side::Top);
        assert_eq!(point, dvec2(340.0, 100.0 - TIP_GAP + TIP_ARROW - 0.5));
        });
    }

    #[test]
    fn tip_pointer_turns_a_quarter_turn_beside_the_control() {
        crate::on_test_cx(|| {
        // A one-line bubble is too short for its corners and a pointer
        // between them, so a side pointer sits at the middle of the edge.
        let anchor = r(300.0, 100.0, 80.0, 24.0);
        let (_, side, point) = hang(anchor, dvec2(100.0, 24.0), TipPlace::Left);
        assert_eq!(side, Side::Left);
        assert_eq!(point, dvec2(300.0 - TIP_GAP + TIP_ARROW - 0.5, 112.0));
        let (_, side, point) = hang(anchor, dvec2(100.0, 24.0), TipPlace::Right);
        assert_eq!(side, Side::Right);
        assert_eq!(point, dvec2(380.0 + TIP_GAP - TIP_ARROW + 0.5, 112.0));
        });
    }

    #[test]
    fn tip_pointer_slides_along_the_bubble_the_window_pushed() {
        crate::on_test_cx(|| {
        // Too near the window's left edge to centre: the bubble is pushed
        // right and the pointer still lands under the control's middle.
        let anchor = r(0.0, 100.0, 40.0, 24.0);
        let (rect, _, point) = hang(anchor, dvec2(120.0, 24.0), TipPlace::Bottom);
        assert_eq!(rect.pos.x, 2.0);
        assert_eq!(point.x, 20.0);
        // With the control's middle off the straight part of the edge, the
        // pointer stops where the corner starts.
        let anchor = r(0.0, 100.0, 10.0, 24.0);
        let (rect, _, point) = hang(anchor, dvec2(120.0, 24.0), TipPlace::Bottom);
        assert_eq!(point.x, rect.pos.x + 0.5 + TIP_BUBBLE_R + TIP_ARROW);
        });
    }

    #[test]
    fn tip_pointer_stays_off_the_corner_of_a_short_tip_on_a_wide_control() {
        crate::on_test_cx(|| {
        let anchor = r(100.0, 100.0, 260.0, 24.0);
        let (rect, _, point) = hang(anchor, dvec2(60.0, 24.0), TipPlace::BottomStart);
        assert_eq!(rect.pos.x, 100.0);
        assert_eq!(point.x, 160.0 - 0.5 - TIP_BUBBLE_R - TIP_ARROW);
        });
    }

    #[test]
    fn tip_beside_a_small_control_moves_to_aim_at_its_middle() {
        crate::on_test_cx(|| {
        // Lined up with the top of a control shorter than the bubble, the
        // pointer's middle-of-the-edge would be below the control's middle:
        // the bubble moves up until the two meet.
        let anchor = r(300.0, 100.0, 16.0, 12.0);
        let (rect, side, point) = hang(anchor, dvec2(100.0, 24.0), TipPlace::LeftStart);
        assert_eq!(side, Side::Left);
        assert_eq!(point.y, anchor.center().y);
        assert!(rect.pos.y < anchor.pos.y);
        // Below a small control, lined up with its start.
        let (rect, side, point) = hang(anchor, dvec2(100.0, 24.0), TipPlace::BottomStart);
        assert_eq!(side, Side::Bottom);
        assert_eq!(point.x, anchor.center().x);
        assert!(rect.pos.x < anchor.pos.x);
        });
    }

    #[test]
    fn tip_without_a_pointer_lines_up_with_the_control() {
        crate::on_test_cx(|| {
        let anchor = r(300.0, 100.0, 16.0, 12.0);
        let (placed, pointer) = hang_bubble(anchor, dvec2(100.0, 24.0), dvec2(800.0, 600.0), TipPlace::BottomStart, false);
        assert!(pointer.is_none());
        assert_eq!(placed.rect.pos, dvec2(300.0, 112.0 + TIP_GAP));
        });
    }
