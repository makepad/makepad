    use super::pointer_capture_tests::{middle, press, send, Target, WINDOW};
    use super::*;
    use std::cell::Cell;

    /// The cap's two stops are half a cap in from the track's ends, and the
    /// middle of its travel is the middle of the control: an 18 point cap on
    /// a 200 point control held 6 off either end travels 170, from 15 to 185.
    #[test]
    fn the_cap_stops_half_a_cap_in_from_either_end() {
        let at = |pos| fader_cap_center(pos, 200.0, 18.0, 6.0);
        assert_eq!(at(0.0), 15.0);
        assert_eq!(at(1.0), 185.0);
        assert_eq!(at(0.5), 100.0, "the middle of the travel is the middle of the track");
        // Stood on end the same law is read back from the far edge, since a
        // desk fader's zero is at the BOTTOM: full value sits fifteen points
        // down from the top, and rest fifteen up from the bottom.
        assert_eq!(200.0 - at(1.0), 15.0);
        assert_eq!(200.0 - at(0.0), 185.0);
        // A control that names neither a cap nor an inset is the whole of
        // its own length, which is what the drag divided by before there
        // were faders.
        let span = |length, cap, inset| {
            fader_cap_center(1.0, length, cap, inset) - fader_cap_center(0.0, length, cap, inset)
        };
        assert_eq!(span(300.0, 0.0, 0.0), 300.0);
        assert_eq!(span(200.0, 18.0, 6.0), 170.0);
        // And a cap with nowhere left to go still leaves a distance to
        // divide by rather than a zero.
        assert_eq!(span(10.0, 18.0, 6.0), 1.0);
    }

    /// The bar grows out of the origin, on the side the value fell.
    #[test]
    fn the_centre_origin_bar_draws_on_the_side_the_value_fell() {
        assert_eq!(fill_span(0.5, 0.8, true), (0.5, 0.8), "a boost fills above unity");
        assert_eq!(fill_span(0.5, 0.2, true), (0.2, 0.5), "and a cut below it");
        assert_eq!(fill_span(0.5, 0.5, true), (0.5, 0.5), "at rest it is a line on the origin");
        // An origin that is not the middle is still the origin: a fader
        // whose unity sits at a quarter of its travel grows from the
        // quarter.
        assert_eq!(fill_span(0.25, 0.9, true), (0.25, 0.9));
        // Off, which is the family's default: from the stop, wherever the
        // default happens to sit.
        assert_eq!(fill_span(0.5, 0.2, false), (0.0, 0.2));
        assert_eq!(fill_span(0.5, 0.8, false), (0.0, 0.8));
    }

    /// The two presets and every property they are made of raise nothing.
    /// A theme token that does not exist, or a property the base has not
    /// got, is only a line in the running app's log; evaluated with that
    /// log held, both faces come up clean.
    #[test]
    fn the_presets_and_their_properties_raise_no_script_error() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            let _ = vm.take_errors();
            vm.capture_errors();
            let _ = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    level := SliderFader{cap_size: 24. track_inset: 4.}
                    gain := SliderFaderY{min: -1. max: 1. default: 0. arc_from_origin: true}
                }
            });
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "{errors:#?}");
        });
    }

    fn motion(abs: Vec2d) -> Event {
        Event::MouseMove(MouseMoveEvent {
            abs,
            lock_delta: Vec2d::default(),
            window_id: WINDOW,
            modifiers: KeyModifiers::default(),
            time: 0.0,
            handled: Cell::new(Area::Empty),
        })
    }

    fn release(abs: Vec2d) -> Event {
        Event::MouseUp(MouseUpEvent {
            abs,
            button: MouseButton::PRIMARY,
            window_id: WINDOW,
            modifiers: KeyModifiers::default(),
            time: 0.0,
        })
    }

    /// One fader lying down and one standing up, the same length and the
    /// same cap, so the same gesture can be asked of both.
    fn scene(cx: &mut Cx) -> WidgetRef {
        cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    flow: Down
                    flat := SliderFader{width: 300. height: 40. default: 0.5}
                    upright := SliderFaderY{width: 40. height: 300. default: 0.5}
                }
            });
            WidgetRef::script_from_value(vm, value)
        })
    }

    fn start(cx: &mut Cx) -> (WidgetRef, WidgetRef, WidgetRef) {
        cx.init_cx_os();
        cx.with_vm(crate::script_mod);
        let root = scene(cx);
        let mut target = Target::new(cx);
        target.draw(cx, &root);
        let flat = root.widget(cx, ids!(flat));
        let upright = root.widget(cx, ids!(upright));
        (root, flat, upright)
    }

    fn value_of(fader: &WidgetRef) -> f64 {
        fader.borrow::<Slider>().unwrap().value()
    }

    /// A press, a move and a release, the button recorded as held in
    /// between the way the platform records it.
    fn drag(cx: &mut Cx, root: &WidgetRef, from: Vec2d, by: Vec2d) {
        cx.fingers.first_mouse_button = Some((MouseButton::PRIMARY, WINDOW));
        send(cx, root, &press(from));
        send(cx, root, &motion(from + by));
        send(cx, root, &release(from + by));
        cx.fingers.first_mouse_button = None;
    }

    /// One gesture on one fader, and the value it left behind.
    ///
    /// A scene of its own for each, because a capture outlives its gesture
    /// here: releasing the mouse digit is the event loop's job -- the
    /// platform calls `Fingers::mouse_up` after dispatching the up -- and a
    /// unit test has no event loop. A second gesture on the same Cx would
    /// be handed to whatever held the first one, which is the very
    /// confusion this test exists to rule out.
    fn dragged(upright: bool, by: Vec2d) -> f64 {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (root, flat, standing) = start(&mut cx);
        let fader = if upright { standing } else { flat };
        let at = middle(&cx, &fader);
        drag(&mut cx, &root, at, by);
        value_of(&fader)
    }

    /// The axis flips the HIT TEST and not merely the drawing. The same
    /// gesture -- sixty points right and sixty points up -- is read off x by
    /// the fader lying down and off y by the one standing up, and since the
    /// two are the same length with the same cap they land on the same
    /// value. Each ignores the other's axis entirely.
    #[test]
    fn the_axis_flip_moves_the_hit_test_with_the_face() {
        let by = Vec2d { x: 60.0, y: -60.0 };
        let (a, b) = (dragged(false, by), dragged(true, by));
        assert!(a > 0.5, "the gesture moved the flat fader up its own axis: {a}");
        assert!((a - b).abs() < 1e-12, "the same gesture, read on each axis: {a} and {b}");
        // Sixty points of a 266 point travel: three hundred long, less an
        // eighteen point cap and eight off either end.
        assert!((a - (0.5 + 60.0 / 266.0)).abs() < 1e-12, "{a}");

        // And the cross axis does nothing at all to either.
        assert_eq!(
            dragged(false, Vec2d { x: 0.0, y: -60.0 }),
            0.5,
            "an upright gesture moved the flat fader"
        );
        assert_eq!(
            dragged(true, Vec2d { x: 60.0, y: 0.0 }),
            0.5,
            "a flat gesture moved the upright fader"
        );
    }

    /// The cap keeps the pointer for the whole drag, and nothing else takes
    /// a second hold of it. A strip of these lives inside a drag-scrolling
    /// column, and the column stands down for exactly as long as this
    /// capture lasts -- so a fader that let go of the pointer mid-drag would
    /// scroll the rack it sits in.
    #[test]
    fn the_cap_holds_the_pointer_for_the_whole_drag() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (root, _flat, upright) = start(&mut cx);
        let face = upright.borrow::<Slider>().unwrap().draw_bg.area();
        let at = middle(&cx, &upright);

        cx.fingers.first_mouse_button = Some((MouseButton::PRIMARY, WINDOW));
        send(&mut cx, &root, &press(at));
        assert!(cx.fingers.is_area_captured(face), "the press took the pointer");
        send(&mut cx, &root, &motion(at + Vec2d { x: 0.0, y: -40.0 }));
        assert!(cx.fingers.is_area_captured(face), "and still held it mid-drag");
        assert!(
            !cx.fingers.is_mouse_held_outside(&[face]),
            "something else took a second hold of the same press"
        );
        send(&mut cx, &root, &release(at + Vec2d { x: 0.0, y: -40.0 }));
        cx.fingers.first_mouse_button = None;
        assert!(value_of(&upright) > 0.5, "the drag moved the value");
    }
