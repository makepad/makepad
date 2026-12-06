    use super::*;

    use crate::button::ButtonAction;
    use crate::makepad_draw::cx_draw::CxDraw;
    use std::cell::Cell;

    const SIZE: DVec2 = DVec2 { x: 800.0, y: 600.0 };

    fn cx() -> crate::PooledCx {
        crate::checkout_test_cx()
    }

    /// Moves the key focus the way the event loop does between events.
    fn settle_focus(cx: &mut Cx) {
        cx.action(());
        cx.handle_actions();
    }

    /// A window-less pass with the overlay a window keeps.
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

    fn drag(abs: DVec2) -> Event {
        Event::MouseMove(MouseMoveEvent {
            abs,
            lock_delta: DVec2::default(),
            window_id: WindowId(1, 1),
            modifiers: KeyModifiers::default(),
            time: 0.0,
            handled: Cell::new(Area::Empty),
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

    fn key(key_code: KeyCode) -> Event {
        Event::KeyDown(KeyEvent { key_code, ..Default::default() })
    }

    fn pressed(actions: &Actions, button: &WidgetRef) -> bool {
        actions
            .iter()
            .filter_map(|action| action.as_widget_action())
            .any(|action| action.widget_uid == button.widget_uid() && matches!(action.cast::<ButtonAction>(), ButtonAction::Pressed(_)))
    }

    /// Every report `dialog` made in `actions`, in order.
    fn reports(actions: &Actions, dialog: &WidgetRef) -> Vec<DialogAction> {
        actions
            .iter()
            .filter_map(|action| action.as_widget_action())
            .filter(|action| action.widget_uid == dialog.widget_uid())
            .map(|action| action.cast::<DialogAction>())
            .filter(|action| *action != DialogAction::None)
            .collect()
    }

    /// Every way out of a dialog, Escape or a press on the scrim, gives the
    /// keyboard back to the button that opened it, as that button is after
    /// the page was drawn again while the dialog was up.
    #[test]
    fn the_keyboard_goes_back_to_the_opener_after_the_page_is_drawn_again() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    flow: Overlay
                    opener := Button{width: 200. height: 40. text: "Ask"}
                    dialog := ConfirmDialog{title: "Sure?"}
                }
            });
            WidgetRef::script_from_value(vm, value)
        });
        let mut target = Target::new(&mut cx);
        target.draw(&mut cx, &root);
        let opener = root.widget(&cx, ids!(opener));
        let dialog = root.widget(&cx, ids!(dialog)).as_dialog();

        for (way, event) in [("Escape", key(KeyCode::Escape)), ("the scrim", release(dvec2(780.0, 580.0)))] {
            cx.set_key_focus(opener.area());
            settle_focus(&mut cx);
            let before = opener.area();
            dialog.open(&mut cx);
            target.draw(&mut cx, &root);
            settle_focus(&mut cx);
            root.redraw(&mut cx);
            target.draw(&mut cx, &root);
            assert_ne!(opener.area(), before, "the page was drawn again, so the opener's handle moved");

            root.handle_event(&mut cx, &event, &mut Scope::empty());
            settle_focus(&mut cx);
            assert!(!dialog.is_open(), "{way} closed the dialog");
            assert!(
                cx.has_key_focus(opener.area()),
                "after {way} the keyboard went to {:?}, not back to the opener at {:?}",
                cx.key_focus(),
                opener.area()
            );
            target.draw(&mut cx, &root);
        }
        });
    }

    /// The rungs are the questions people ask, and they only go up. Full
    /// takes the room it is given rather than a width of its own.
    #[test]
    fn the_size_rungs_climb_and_full_is_not_a_number() {
        crate::on_test_cx(|| {
        let rungs = [DialogSize::Xs, DialogSize::Sm, DialogSize::Md, DialogSize::Lg, DialogSize::Xl];
        for side in [PanelEdge::Center, PanelEdge::Left, PanelEdge::Right, PanelEdge::Top, PanelEdge::Bottom] {
            let sizes: Vec<f64> = rungs.iter().map(|s| s.extent(side).unwrap()).collect();
            assert!(sizes.windows(2).all(|w| w[0] < w[1]), "{side:?}: {sizes:?} must climb");
            assert_eq!(DialogSize::Full.extent(side), None, "{side:?}");
        }
        // In the middle the extent is the width a card always had.
        for size in rungs {
            assert_eq!(size.extent(PanelEdge::Center), size.width());
        }
        assert_eq!(DialogSize::Full.width(), None);
        });
    }

    /// A side decides whether the panel is a column or a row, and the size
    /// means the other thing on each.
    #[test]
    fn the_side_decides_what_the_size_means() {
        crate::on_test_cx(|| {
        assert!(PanelEdge::Left.is_column());
        assert!(PanelEdge::Right.is_column());
        assert!(!PanelEdge::Top.is_column());
        assert!(!PanelEdge::Bottom.is_column());
        assert!(!PanelEdge::Center.is_edge());
        // A column is wider than a row is tall at the same rung: a list of
        // things needs width, a set of choices needs less height.
        assert!(DialogSize::Md.extent(PanelEdge::Left).unwrap() > DialogSize::Md.extent(PanelEdge::Top).unwrap());
        assert_eq!(DialogSize::Md.extent(PanelEdge::Left), DialogSize::Md.extent(PanelEdge::Right));
        assert_eq!(DialogSize::Md.extent(PanelEdge::Top), DialogSize::Md.extent(PanelEdge::Bottom));
        // The rungs a drawer had before it was a dialog, to the point.
        let panel = |side| [DialogSize::Sm, DialogSize::Md, DialogSize::Lg].map(|s: DialogSize| s.extent(side).unwrap());
        assert_eq!(panel(PanelEdge::Left), [260.0, 360.0, 520.0]);
        assert_eq!(panel(PanelEdge::Bottom), [180.0, 300.0, 460.0]);
        });
    }

    /// A sheet's three rungs climb — on a window whose half actually falls
    /// between the other two. A 300pt sheet only has three distinct rungs
    /// in a window between 192 and 600 tall; taller than that and half the
    /// room is past the panel itself, which the clamp test below covers.
    #[test]
    fn the_sheet_rungs_climb() {
        crate::on_test_cx(|| {
        let base = DialogSize::Md.extent(PanelEdge::Bottom).unwrap();
        let room = 500.0;
        let peek = detent_extent(SheetDetent::Collapsed, base, room);
        let half = detent_extent(SheetDetent::Half, base, room);
        let full = detent_extent(SheetDetent::Expanded, base, room);
        assert!(peek < half && half < full, "{peek} {half} {full} must climb");
        assert_eq!(full, base, "expanded is what the panel's own size asks for");
        });
    }

    /// Half the room is clamped into the two rungs either side of it: on a
    /// short window half of it is less than a peek, and on a tall one it is
    /// more than the panel ever asked for.
    #[test]
    fn the_half_rung_is_clamped_into_the_ones_it_sits_between() {
        crate::on_test_cx(|| {
        let base = 300.0;
        assert_eq!(
            detent_extent(SheetDetent::Half, base, 60.0),
            SHEET_COLLAPSED,
            "a short window: half of it is below the peek, so the peek wins"
        );
        assert_eq!(
            detent_extent(SheetDetent::Half, base, 4000.0),
            base,
            "a tall window: half of it is past the panel, so the panel wins"
        );
        });
    }

    /// A panel smaller than a peek never claims to be taller than it is.
    #[test]
    fn a_panel_shorter_than_a_peek_is_still_only_itself() {
        crate::on_test_cx(|| {
        let base = 40.0;
        for rung in [SheetDetent::Collapsed, SheetDetent::Half, SheetDetent::Expanded] {
            assert!(
                detent_extent(rung, base, 900.0) <= base,
                "{rung:?} must not exceed the panel's own size"
            );
        }
        });
    }

    /// Letting go settles at the nearest rung.
    #[test]
    fn a_drag_settles_at_the_rung_it_is_nearest() {
        crate::on_test_cx(|| {
        let (peek, half, full) = (96.0, 450.0, 300.0_f64.max(450.0));
        assert_eq!(settle_detent(100.0, peek, half, full), Some(SheetDetent::Collapsed));
        assert_eq!(settle_detent(440.0, peek, half, full), Some(SheetDetent::Half));
        assert_eq!(settle_detent(peek, peek, half, full), Some(SheetDetent::Collapsed));
        });
    }

    /// Dragged most of the way down, letting go closes it rather than
    /// leaving a sliver on screen the pointer has already left.
    #[test]
    fn a_drag_below_the_lowest_rung_lets_the_sheet_go() {
        crate::on_test_cx(|| {
        assert_eq!(settle_detent(10.0, 96.0, 450.0, 600.0), None);
        assert_eq!(settle_detent(0.0, 96.0, 450.0, 600.0), None);
        assert!(
            settle_detent(48.0, 96.0, 450.0, 600.0).is_some(),
            "exactly at the threshold still settles: dismissing is the far side of it"
        );
        });
    }

    /// A page filled by a list-like button, the button that opens the
    /// drawer, and a drawer from the left with a row in its body.
    fn page(cx: &mut Cx) -> WidgetRef {
        cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    flow: Down
                    opener := Button{text: "open"}
                    under := Button{width: Fill height: Fill text: "under"}
                    drawer := Drawer{
                        content +: {
                            body +: {
                                row := Button{width: Fill height: 40. text: "row"}
                            }
                        }
                    }
                }
            });
            WidgetRef::script_from_value(vm, value)
        })
    }

    /// Open, and put the panel in place without waiting out its slide.
    fn open_in_place(cx: &mut Cx, target: &mut Target, root: &WidgetRef, id: &[LiveId]) {
        let dialog = root.widget(cx, id);
        dialog.as_dialog().open(cx);
        if let Some(mut inner) = dialog.borrow_mut::<Dialog>() {
            inner.slide = 1.0;
            inner.sliding = false;
        }
        target.draw(cx, root);
    }

    /// The drawer and the two sheets are dialogs with a side chosen and no
    /// answers: the markup is read by nothing the compiler checks, so
    /// building them is what proves the presets say what they mean. A plain
    /// dialog stands in the middle, with its answers and no handle.
    #[test]
    fn a_drawer_is_a_dialog_with_a_side_and_no_answers() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    flow: Overlay
                    plain := Dialog{}
                    drawer := Drawer{}
                    side := SideSheet{}
                    sheet := BottomSheet{}
                }
            });
            WidgetRef::script_from_value(vm, value)
        });
        let mut target = Target::new(&mut cx);
        target.draw(&mut cx, &root);
        for (id, side, size, grabber) in [
            (ids!(plain), PanelEdge::Center, DialogSize::Sm, false),
            (ids!(drawer), PanelEdge::Left, DialogSize::Md, false),
            (ids!(side), PanelEdge::Right, DialogSize::Md, false),
            (ids!(sheet), PanelEdge::Bottom, DialogSize::Md, true),
        ] {
            let dialog = root.widget(&cx, id);
            {
                let inner = dialog.borrow::<Dialog>().unwrap_or_else(|| panic!("{id:?} is not a Dialog"));
                assert_eq!((inner.side, inner.size, inner.grabber), (side, size, grabber), "{id:?}");
                assert_eq!(inner.detent, SheetDetent::Expanded, "{id:?}");
                assert!(inner.dismissable, "{id:?}");
                assert_eq!(inner.confirm_text.is_empty(), side.is_edge(), "{id:?}: only a card asks");
            }
            open_in_place(&mut cx, &mut target, &root, id);
            let drawn = |name: &[LiveId]| {
                let rect = dialog.widget(&cx, name).area().rect(&cx);
                rect.size.x > 0.0 && rect.size.y > 0.0
            };
            assert_eq!(drawn(ids!(footer)), !side.is_edge(), "{id:?}: the row of answers");
            assert_eq!(drawn(ids!(confirm)), !side.is_edge(), "{id:?}: the default answer");
            assert_eq!(drawn(ids!(grab)), grabber, "{id:?}: the grabber");
            assert!(drawn(ids!(close)), "{id:?}: the close mark");
            let panel = dialog.widget(&cx, ids!(content)).area().rect(&cx);
            let want = match side {
                PanelEdge::Center => Rect { pos: dvec2(190.0, panel.pos.y), size: dvec2(420.0, panel.size.y) },
                PanelEdge::Left => Rect { pos: dvec2(0.0, 0.0), size: dvec2(360.0, 600.0) },
                PanelEdge::Right => Rect { pos: dvec2(440.0, 0.0), size: dvec2(360.0, 600.0) },
                PanelEdge::Top => Rect { pos: dvec2(0.0, 0.0), size: dvec2(800.0, 300.0) },
                PanelEdge::Bottom => Rect { pos: dvec2(0.0, 300.0), size: dvec2(800.0, 300.0) },
            };
            assert_eq!(panel, want, "{id:?} stands where its side puts it");
            if side == PanelEdge::Center {
                let middle = panel.pos.y + panel.size.y * 0.5;
                assert!((middle - 300.0).abs() < 1.0, "the card is centred, not at {middle}");
            }
            dialog.as_dialog().close(&mut cx);
            target.draw(&mut cx, &root);
        }
        });
    }

    /// The markup is read by nothing the compiler checks, and a mistake in
    /// it is only a line in the running app's log. Evaluated with that log
    /// held, the presets and the properties they are made of raise nothing.
    #[test]
    fn the_presets_and_their_properties_raise_no_script_error() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        cx.with_vm(|vm| {
            // Registering the library is every other widget's business too.
            let _ = vm.take_errors();
            vm.capture_errors();
            let _ = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    filters := Dialog{side: PanelEdge.Right size: Xl grabber: true detent: SheetDetent.Collapsed slide_secs: 0.2}
                    nav := Drawer{size: Xs content +: {body +: {Label{text: "a row"}}}}
                    details := SideSheet{size: Full}
                    sheet := BottomSheet{detent: SheetDetent.Half}
                    card := Dialog{side: PanelEdge.Center}
                }
            });
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "{errors:#?}");
        });
        });
    }

    /// `side` alone puts a dialog on an edge: the alignment that centres a
    /// card does not move the panel, and the answers stay with it.
    #[test]
    fn a_dialog_given_a_side_stands_on_it_with_its_answers() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    flow: Overlay
                    filters := Dialog{side: PanelEdge.Right size: Lg confirm_text: "Apply" cancel_text: "Reset"}
                }
            });
            WidgetRef::script_from_value(vm, value)
        });
        let mut target = Target::new(&mut cx);
        target.draw(&mut cx, &root);
        open_in_place(&mut cx, &mut target, &root, ids!(filters));
        let dialog = root.widget(&cx, ids!(filters));
        let panel = dialog.widget(&cx, ids!(content)).area().rect(&cx);
        assert_eq!(panel, Rect { pos: dvec2(280.0, 0.0), size: dvec2(520.0, 600.0) });
        let confirm = dialog.widget(&cx, ids!(confirm)).area().rect(&cx);
        assert!(confirm.size.x > 0.0 && panel.contains(confirm.pos), "the answers are in the panel");

        let actions = cx.capture_actions(|cx| root.handle_event(cx, &key(KeyCode::ReturnKey), &mut Scope::empty()));
        assert_eq!(reports(&actions, &dialog), vec![DialogAction::Confirmed]);
        assert!(!dialog.as_dialog().is_open());
        });
    }

    /// Return answers a dialog that has a default answer and is left to the
    /// inside of one that has none: a list in a drawer chooses with it.
    #[test]
    fn return_is_left_to_a_panel_with_no_answer() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let root = page(&mut cx);
        let mut target = Target::new(&mut cx);
        target.draw(&mut cx, &root);
        open_in_place(&mut cx, &mut target, &root, ids!(drawer));
        let drawer = root.widget(&cx, ids!(drawer));
        for code in [KeyCode::ReturnKey, KeyCode::NumpadEnter] {
            let actions = cx.capture_actions(|cx| root.handle_event(cx, &key(code), &mut Scope::empty()));
            assert!(reports(&actions, &drawer).is_empty(), "{code:?} answered a drawer that asks nothing");
            assert!(drawer.as_dialog().is_open(), "{code:?} closed the drawer");
        }
        let actions = cx.capture_actions(|cx| root.handle_event(cx, &key(KeyCode::Escape), &mut Scope::empty()));
        assert_eq!(reports(&actions, &drawer), vec![DialogAction::Dismissed]);
        assert!(drawer.as_dialog().dismissed(&actions), "one report, so a lookup by widget finds it");
        });
    }

    /// A panel given no time to slide stands in place on the frame it
    /// opens; one with time starts at its edge.
    #[test]
    fn a_drawer_given_no_time_to_slide_is_in_place_at_once() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let root = page(&mut cx);
        let mut target = Target::new(&mut cx);
        target.draw(&mut cx, &root);
        let drawer = root.widget(&cx, ids!(drawer));
        for (secs, at) in [(SLIDE_FLOOR_SECS, 0.0), (0.0, 0.0), (0.3, -360.0)] {
            if let Some(mut inner) = drawer.borrow_mut::<Dialog>() {
                inner.slide_secs = secs;
            }
            let actions = cx.capture_actions(|cx| drawer.as_dialog().open(cx));
            assert_eq!(reports(&actions, &drawer), vec![DialogAction::Opened]);
            assert_eq!(drawer.as_dialog().answered(&actions), None, "coming up is not an answer");
            target.draw(&mut cx, &root);
            let panel = drawer.widget(&cx, ids!(content)).area().rect(&cx);
            assert_eq!(panel.pos.x, at, "a slide of {secs}s opens with the panel at {}", panel.pos.x);
            drawer.as_dialog().close(&mut cx);
            target.draw(&mut cx, &root);
        }
        });
    }

    /// The keyboard goes back to the button that opened the drawer, though
    /// the page was drawn again while the drawer was out.
    #[test]
    fn closing_gives_the_keyboard_back_to_the_opener_after_the_page_redraws() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let root = page(&mut cx);
        let mut target = Target::new(&mut cx);
        target.draw(&mut cx, &root);
        let opener = root.widget(&cx, ids!(opener));
        cx.set_key_focus(opener.area());
        settle_focus(&mut cx);
        let before = opener.area();

        open_in_place(&mut cx, &mut target, &root, ids!(drawer));
        settle_focus(&mut cx);
        assert!(!cx.has_key_focus(opener.area()), "the drawer took the keyboard");
        root.redraw(&mut cx);
        target.draw(&mut cx, &root);
        assert_ne!(opener.area(), before, "the page was drawn again");

        root.widget(&cx, ids!(drawer)).as_dialog().close(&mut cx);
        settle_focus(&mut cx);
        assert!(cx.has_key_focus(opener.area()), "the keyboard went to {:?}, not the opener {:?}", cx.key_focus(), opener.area());
        });
    }

    /// A press on a row in the drawer reaches the row, and a press on the
    /// scrim sends the drawer back, even when the list the drawer lies over
    /// is walked first; that list hears neither.
    #[test]
    fn a_press_in_the_drawer_never_reaches_the_list_under_it() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let root = page(&mut cx);
        let mut target = Target::new(&mut cx);
        target.draw(&mut cx, &root);
        open_in_place(&mut cx, &mut target, &root, ids!(drawer));
        let under = root.widget(&cx, ids!(under));
        let drawer = root.widget(&cx, ids!(drawer));
        let row = root.widget(&cx, ids!(row));
        let walk = |cx: &mut Cx, event: &Event| {
            cx.capture_actions(|cx| {
                under.handle_event(cx, event, &mut Scope::empty());
                drawer.handle_event(cx, event, &mut Scope::empty());
            })
        };

        let rect = row.area().rect(&cx);
        assert!(rect.size.x > 0.0, "the row is drawn");
        let on_row = rect.pos + rect.size * 0.5;
        assert!(under.area().rect(&cx).contains(on_row), "the row lies over the list");
        let actions = walk(&mut cx, &press(on_row));
        assert!(pressed(&actions, &row), "the row did not hear its press");
        assert!(!pressed(&actions, &under), "the list under the drawer took the press");
        walk(&mut cx, &release(on_row));
        assert!(drawer.as_dialog().is_open());

        let on_scrim = dvec2(700.0, 300.0);
        let actions = walk(&mut cx, &press(on_scrim));
        assert!(!pressed(&actions, &under), "the list under the scrim took the press");
        let actions = walk(&mut cx, &release(on_scrim));
        assert!(!drawer.as_dialog().is_open(), "a press on the scrim sends the drawer back");
        assert_eq!(reports(&actions, &drawer), vec![DialogAction::Dismissed], "and says so once");
        assert!(drawer.as_dialog().dismissed(&actions), "so a lookup by widget finds the drawer's own report");
        assert_eq!(cx.sweep_lock_area(), None, "and gives the pointer back");
        });
    }

    /// A press another control is holding is not the sheet's to use. The
    /// close mark takes the press and keeps it, so the grabber does not
    /// start a resize under it, and the release — far outside the card, as
    /// the end of a drag usually is — is not read as a press on the scrim.
    #[test]
    fn a_press_another_control_holds_neither_drags_the_sheet_nor_dismisses_it() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    flow: Overlay
                    sheet := BottomSheet{title: "Choices"}
                }
            });
            WidgetRef::script_from_value(vm, value)
        });
        let mut target = Target::new(&mut cx);
        target.draw(&mut cx, &root);
        open_in_place(&mut cx, &mut target, &root, ids!(sheet));
        let sheet = root.widget(&cx, ids!(sheet));
        let panel = |cx: &Cx| sheet.widget(cx, ids!(content)).area().rect(cx);
        let was = panel(&cx).size.y;

        // The close mark is a control inside the card: its press captures
        // the mouse and holds it until the release.
        let close = sheet.widget(&cx, ids!(close)).area();
        let close_rect = close.rect(&cx);
        assert!(close_rect.size.x > 0.0, "the close mark is drawn");
        sheet.handle_event(&mut cx, &press(close_rect.pos + close_rect.size * 0.5), &mut Scope::empty());
        assert!(cx.fingers.is_area_captured(close), "the close mark holds the mouse");

        // A press that reaches the grabber while it is held starts nothing.
        let grab = sheet.widget(&cx, ids!(grab)).area().rect(&cx);
        let held = grab.pos + grab.size * 0.5;
        sheet.handle_event(&mut cx, &press(held), &mut Scope::empty());
        sheet.handle_event(&mut cx, &drag(held + dvec2(0.0, 120.0)), &mut Scope::empty());
        target.draw(&mut cx, &root);
        assert_eq!(panel(&cx).size.y, was, "the panel stood still");

        // And letting go outside the card ends that drag, nothing else.
        let outside = dvec2(20.0, 20.0);
        assert!(!panel(&cx).contains(outside), "the release lands off the card");
        let actions = cx.capture_actions(|cx| sheet.handle_event(cx, &release(outside), &mut Scope::empty()));
        assert_eq!(reports(&actions, &sheet), vec![], "no answer of any kind");
        assert!(sheet.as_dialog().is_open(), "the sheet stayed up");
        });
    }

    /// A cancel that ends only some capture of a mouse press still held (a
    /// list recycled the row the press landed on) leaves the dialog's
    /// protection in place: the real release off the card, when it comes, is
    /// still not read as a press on the scrim.
    #[test]
    fn a_partial_cancel_keeps_a_card_press_from_dismissing_on_its_release() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    flow: Overlay
                    sheet := BottomSheet{title: "Choices"}
                }
            });
            WidgetRef::script_from_value(vm, value)
        });
        let mut target = Target::new(&mut cx);
        target.draw(&mut cx, &root);
        open_in_place(&mut cx, &mut target, &root, ids!(sheet));
        let sheet = root.widget(&cx, ids!(sheet));
        let card = sheet.widget(&cx, ids!(content)).area().rect(&cx);
        assert!(card.size.x > 0.0, "the card is drawn");
        sheet.handle_event(&mut cx, &press(card.pos + card.size * 0.5), &mut Scope::empty());
        // Some capture of the still-held press is cancelled — not the press.
        let mouse: crate::event::DigitId = live_id!(mouse).into();
        let partial = finger_cancel(&mut cx, mouse, crate::event::DigitDevice::Mouse { button: MouseButton::PRIMARY }, false);
        sheet.handle_event(&mut cx, &partial, &mut Scope::empty());
        let outside = dvec2(20.0, 20.0);
        assert!(!card.contains(outside));
        let actions = cx.capture_actions(|cx| sheet.handle_event(cx, &release(outside), &mut Scope::empty()));
        assert_eq!(reports(&actions, &sheet), vec![], "the card press's release dismissed the sheet");
        assert!(sheet.as_dialog().is_open());
        });
    }

    /// A `FingerCancel` for `digit`; with `taken_away` the press itself was
    /// cancelled first (`cancel_digit`), as a host or the OS does.
    fn finger_cancel(cx: &mut Cx, digit: crate::event::DigitId, device: crate::event::DigitDevice, taken_away: bool) -> Event {
        if taken_away {
            cx.fingers.cancel_digit(digit);
        }
        Event::FingerCancel(crate::event::FingerCancelEvent {
            window_id: WindowId(1, 1),
            digit_id: digit,
            device,
            abs: dvec2(1.0, 1.0),
            time: 1.0,
            modifiers: KeyModifiers::default(),
        })
    }

    /// A control that takes the pointer AFTER the drag started stops it
    /// there. The press on the grabber was the sheet's — nothing held the
    /// mouse then — but the rule is asked at the press and on every move,
    /// and the moment another control owns the pointer the resize lets go
    /// and the panel goes back to where the press found it.
    #[test]
    fn a_sheet_lets_go_when_another_control_takes_the_pointer_mid_drag() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    flow: Overlay
                    sheet := BottomSheet{title: "Choices"}
                }
            });
            WidgetRef::script_from_value(vm, value)
        });
        let mut target = Target::new(&mut cx);
        target.draw(&mut cx, &root);
        open_in_place(&mut cx, &mut target, &root, ids!(sheet));
        let sheet = root.widget(&cx, ids!(sheet));
        let panel = |cx: &Cx| sheet.widget(cx, ids!(content)).area().rect(cx);
        let was = panel(&cx).size.y;

        // A press nothing else is holding: the grabber takes it, and the
        // sheet follows the hand.
        let grab = sheet.widget(&cx, ids!(grab)).area().rect(&cx);
        let held = grab.pos + grab.size * 0.5;
        sheet.handle_event(&mut cx, &press(held), &mut Scope::empty());
        sheet.handle_event(&mut cx, &drag(held + dvec2(0.0, 60.0)), &mut Scope::empty());
        target.draw(&mut cx, &root);
        assert_eq!(panel(&cx).size.y, was - 60.0, "the drag started and the sheet moved");

        // Now a control inside the card takes the mouse.
        let close = sheet.widget(&cx, ids!(close)).area();
        let close_rect = close.rect(&cx);
        sheet.handle_event(&mut cx, &press(close_rect.pos + close_rect.size * 0.5), &mut Scope::empty());
        assert!(cx.fingers.is_area_captured(close), "the close mark holds the mouse");

        // From here the moves are not the sheet's, and the resize that was
        // under way is undone rather than carried on with.
        sheet.handle_event(&mut cx, &drag(held + dvec2(0.0, 120.0)), &mut Scope::empty());
        target.draw(&mut cx, &root);
        assert_eq!(panel(&cx).size.y, was, "the sheet let go and went back");
        sheet.handle_event(&mut cx, &drag(held + dvec2(0.0, 180.0)), &mut Scope::empty());
        target.draw(&mut cx, &root);
        assert_eq!(panel(&cx).size.y, was, "and stays put for the rest of the drag");

        // And letting go settles nothing: there was no drag left to end.
        let actions = cx.capture_actions(|cx| {
            sheet.handle_event(cx, &release(held + dvec2(0.0, 180.0)), &mut Scope::empty())
        });
        assert_eq!(reports(&actions, &sheet), vec![], "no rung was chosen by a pointer we did not own");
        assert!(sheet.as_dialog().is_open(), "and the sheet is still up");
        });
    }

    /// The grabber is a handle: the sheet follows it, settles at the rung
    /// it was let go nearest, says which, and goes back when it is pulled
    /// below the lowest one.
    #[test]
    fn a_sheet_follows_its_grabber_and_settles_on_a_rung() {
        crate::on_test_cx(|| {
        let mut cx = cx();
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    flow: Overlay
                    sheet := BottomSheet{title: "Choices"}
                }
            });
            WidgetRef::script_from_value(vm, value)
        });
        let mut target = Target::new(&mut cx);
        target.draw(&mut cx, &root);
        open_in_place(&mut cx, &mut target, &root, ids!(sheet));
        let sheet = root.widget(&cx, ids!(sheet));
        let panel = |cx: &Cx| sheet.widget(cx, ids!(content)).area().rect(cx);
        assert_eq!(panel(&cx), Rect { pos: dvec2(0.0, 300.0), size: dvec2(800.0, 300.0) }, "open at its full size");

        let grab = sheet.widget(&cx, ids!(grab)).area().rect(&cx);
        assert!(grab.size.x > 0.0, "the grabber is drawn");
        let held = grab.pos + grab.size * 0.5;
        sheet.handle_event(&mut cx, &press(held), &mut Scope::empty());
        sheet.handle_event(&mut cx, &drag(held + dvec2(0.0, 120.0)), &mut Scope::empty());
        target.draw(&mut cx, &root);
        assert_eq!(panel(&cx).size.y, 180.0, "the panel follows the hand");

        // 180 is nearer the peek at 96 than the full 300, which is also
        // where half of a 600 window clamps to.
        let actions = cx.capture_actions(|cx| sheet.handle_event(cx, &release(held + dvec2(0.0, 120.0)), &mut Scope::empty()));
        assert_eq!(reports(&actions, &sheet), vec![DialogAction::DetentChanged(SheetDetent::Collapsed)]);
        assert_eq!(sheet.as_dialog().detent_changed(&actions), Some(SheetDetent::Collapsed));
        assert_eq!(sheet.as_dialog().detent(), SheetDetent::Collapsed);
        assert!(sheet.as_dialog().is_open(), "letting go of the grabber is not a press on the scrim");
        target.draw(&mut cx, &root);
        assert_eq!(panel(&cx).size.y, SHEET_COLLAPSED);

        sheet.as_dialog().set_detent(&mut cx, SheetDetent::Expanded);
        target.draw(&mut cx, &root);
        assert_eq!(panel(&cx).size.y, 300.0, "a rung set by hand is stood at");

        let grab = sheet.widget(&cx, ids!(grab)).area().rect(&cx);
        let held = grab.pos + grab.size * 0.5;
        sheet.handle_event(&mut cx, &press(held), &mut Scope::empty());
        sheet.handle_event(&mut cx, &drag(held + dvec2(0.0, 280.0)), &mut Scope::empty());
        let actions = cx.capture_actions(|cx| sheet.handle_event(cx, &release(held + dvec2(0.0, 280.0)), &mut Scope::empty()));
        assert_eq!(reports(&actions, &sheet), vec![DialogAction::Dismissed]);
        assert!(!sheet.as_dialog().is_open(), "pulled below the peek, the sheet goes back");
        });
    }
