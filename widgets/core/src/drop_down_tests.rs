    use super::*;
    use crate::makepad_draw::cx_draw::CxDraw;
    use crate::makepad_platform::event::{ScrollEvent, ScrollPhase};
    use crate::scroll_bars::ScrollExtent;
    use std::cell::Cell;

    const SIZE: DVec2 = DVec2 { x: 800.0, y: 600.0 };
    const WINDOW: WindowId = WindowId(1, 1);

    /// A window-less pass with the overlay a window keeps, which is where
    /// the list draws.
    struct Target {
        pass: DrawPass,
        draw_list: DrawList2d,
        overlay: Overlay,
        /// The part of the page the pass shows.
        shows: Rect,
    }

    impl Target {
        fn new(cx: &mut Cx) -> Self {
            let overlay = cx.with_vm(|vm| Overlay::script_new(vm));
            Target { pass: DrawPass::new(cx), draw_list: DrawList2d::new(cx), overlay, shows: Rect { pos: DVec2::default(), size: SIZE } }
        }

        fn draw(&mut self, cx: &mut Cx, root: &WidgetRef) {
            self.pass.set_size(cx, self.shows.size);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.set_pass_shift_scale(&self.pass, self.shows.pos, dvec2(1.0, 1.0));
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

    /// A page holding one dropdown of a hundred items, its list capped at
    /// 200 points.
    fn page(cx: &mut Cx) -> (WidgetRef, WidgetRef, Target) {
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    flow: Down
                    pick := DropDown{width: 150. popup_max_height: 200.}
                }
            });
            WidgetRef::script_from_value(vm, value)
        });
        let labels = (0..100).map(|i| format!("Item {i}")).collect();
        root.drop_down(cx, ids!(pick)).set_labels(cx, labels);
        let mut target = Target::new(cx);
        target.draw(cx, &root);
        let pick = root.widget(cx, ids!(pick));
        (root, pick, target)
    }

    fn open(cx: &mut Cx, root: &WidgetRef, pick: &WidgetRef, target: &mut Target) {
        pick.borrow_mut::<DropDown>().unwrap().set_active(cx);
        target.draw(cx, root);
    }

    fn is_open(pick: &WidgetRef) -> bool {
        pick.borrow::<DropDown>().unwrap().is_active
    }

    /// The open list, read through the store every dropdown on the template
    /// shares.
    fn menu<R>(cx: &mut Cx, pick: &WidgetRef, f: impl FnOnce(&mut Cx, &PopupMenu) -> R) -> R {
        let key = pick.borrow::<DropDown>().unwrap().popup_menu_key();
        let global = cx.global::<PopupMenuGlobal>().clone();
        let map = global.map.borrow();
        f(cx, map.get(&key).expect("the dropdown has no list"))
    }

    fn menu_rect(cx: &mut Cx, pick: &WidgetRef) -> Rect {
        menu(cx, pick, |cx, menu| menu.area().rect(cx))
    }

    fn extent(cx: &mut Cx, pick: &WidgetRef) -> ScrollExtent {
        menu(cx, pick, |_, menu| menu.scroll_bars().extent())
    }

    fn row(cx: &mut Cx, pick: &WidgetRef, index: u64) -> Rect {
        menu(cx, pick, |cx, menu| {
            menu.item_refs()
                .find(|(id, _)| *id == LiveId(index))
                .map(|(_, item)| item.area().rect(cx))
                .expect("the row was not drawn")
        })
    }

    fn inside(inner: Rect, outer: Rect) -> bool {
        inner.pos.y >= outer.pos.y - 0.01
            && inner.pos.y + inner.size.y <= outer.pos.y + outer.size.y + 0.01
            && inner.pos.x >= outer.pos.x - 0.01
            && inner.pos.x + inner.size.x <= outer.pos.x + outer.size.x + 0.01
    }

    fn wheel(at: DVec2, dy: f64) -> Event {
        Event::Scroll(ScrollEvent {
            window_id: WINDOW,
            scroll: dvec2(0.0, dy),
            abs: at,
            modifiers: KeyModifiers::default(),
            handled_x: Cell::new(false),
            handled_y: Cell::new(false),
            is_mouse: true,
            time: 0.0,
            phase: ScrollPhase::None,
        })
    }

    fn press(abs: DVec2) -> Event {
        Event::MouseDown(MouseDownEvent {
            abs,
            button: MouseButton::PRIMARY,
            window_id: WINDOW,
            modifiers: KeyModifiers::default(),
            handled: Cell::new(Area::Empty),
            time: 1.0,
        })
    }

    fn drag(abs: DVec2) -> Event {
        Event::MouseMove(MouseMoveEvent {
            abs,
            lock_delta: DVec2::default(),
            window_id: WINDOW,
            modifiers: KeyModifiers::default(),
            time: 1.1,
            handled: Cell::new(Area::Empty),
        })
    }

    fn release(abs: DVec2) -> Event {
        Event::MouseUp(MouseUpEvent {
            abs,
            button: MouseButton::PRIMARY,
            window_id: WINDOW,
            modifiers: KeyModifiers::default(),
            time: 1.2,
        })
    }

    fn key(key_code: KeyCode) -> Event {
        Event::KeyDown(KeyEvent { key_code, ..Default::default() })
    }

    /// Every choice the dropdown reported out of these events.
    fn send(cx: &mut Cx, root: &WidgetRef, pick: &WidgetRef, events: &[Event]) -> Vec<usize> {
        let mut chosen = Vec::new();
        for event in events {
            let actions = cx.capture_actions(|cx| root.handle_event(cx, event, &mut Scope::empty()));
            chosen.extend(
                actions
                    .iter()
                    .filter_map(|action| action.as_widget_action())
                    .filter(|action| action.widget_uid == pick.widget_uid())
                    .filter_map(|action| match action.cast::<DropDownAction>() {
                        DropDownAction::Select(index) => Some(index),
                        DropDownAction::None => None,
                    }),
            );
        }
        chosen
    }

    /// A hundred items capped at 200 points show in a scroll area: the list
    /// is no taller than its cap and holds more than it shows, the wheel
    /// moves the rows by the wheel's delta, and the last row can be reached.
    #[test]
    fn a_capped_list_scrolls_its_items_by_the_wheel() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let (root, pick, mut target) = page(&mut cx);
            open(&mut cx, &root, &pick, &mut target);

            let list = menu_rect(&mut cx, &pick);
            assert!(
                list.size.y > 0.0 && list.size.y <= 200.0 + 0.01,
                "the list is {} points tall, past its cap of 200",
                list.size.y
            );
            let shown = extent(&mut cx, &pick);
            assert!(
                shown.visible.y > 0.0 && shown.total.y > shown.visible.y,
                "the list holds no more than it shows: {shown:?}"
            );
            assert_eq!(shown.pos.y, 0.0, "the first row is chosen, so the list starts at the top");
            let first = row(&mut cx, &pick, 0);

            let over_list = list.pos + list.size * 0.5;
            let chosen = send(&mut cx, &root, &pick, &[wheel(over_list, 50.0)]);
            assert!(chosen.is_empty(), "the wheel chose {chosen:?}");
            assert_eq!(extent(&mut cx, &pick).pos.y, 50.0, "the wheel moved the list by its delta");
            target.draw(&mut cx, &root);
            assert_eq!(menu_rect(&mut cx, &pick), list, "the list moved instead of its rows");
            let moved = row(&mut cx, &pick, 0);
            assert!(
                (moved.pos.y - (first.pos.y - 50.0)).abs() < 0.01,
                "the rows did not move with the list: the first row went from {} to {}",
                first.pos.y,
                moved.pos.y
            );

            // All the way down: the last row comes into the list.
            send(&mut cx, &root, &pick, &[wheel(over_list, 100_000.0)]);
            let shown = extent(&mut cx, &pick);
            assert_eq!(shown.pos.y, shown.total.y - shown.visible.y, "the wheel stops at the end");
            target.draw(&mut cx, &root);
            let list = menu_rect(&mut cx, &pick);
            let last = row(&mut cx, &pick, 99);
            assert!(inside(last, list), "the last row {last:?} is not inside the list {list:?}");
            assert!(is_open(&pick), "scrolling closed the list");
        });
    }

    /// A page holding one dropdown of `n` items near the bottom edge of the
    /// window, its list left uncapped.
    fn low_page(cx: &mut Cx, n: usize) -> (WidgetRef, WidgetRef, Target) {
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    flow: Down
                    View{width: Fill height: 560.}
                    pick := DropDown{width: 150.}
                }
            });
            WidgetRef::script_from_value(vm, value)
        });
        let labels = (0..n).map(|i| format!("Item {i}")).collect();
        root.drop_down(cx, ids!(pick)).set_labels(cx, labels);
        let mut target = Target::new(cx);
        target.draw(cx, &root);
        let pick = root.widget(cx, ids!(pick));
        (root, pick, target)
    }

    /// A page holding one dropdown of `n` items at the foot of a panel that
    /// its parent aligns to the bottom of the window, the way an app hangs a
    /// panel in a corner: the face is drawn a panel too high and only comes
    /// down when its parents end, after the list was laid out.
    fn aligned_low_page(cx: &mut Cx, n: usize) -> (WidgetRef, WidgetRef, Target) {
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill
                    height: Fill
                    align: Align{x: 0.0, y: 1.0}
                    View{
                        width: Fit
                        height: Fit
                        flow: Down
                        padding: Inset{left: 18, right: 0, top: 0, bottom: 26}
                        View{width: 150. height: 40.}
                        pick := DropDown{width: 150.}
                    }
                }
            });
            WidgetRef::script_from_value(vm, value)
        });
        let labels = (0..n).map(|i| format!("Item {i}")).collect();
        root.drop_down(cx, ids!(pick)).set_labels(cx, labels);
        let mut target = Target::new(cx);
        target.draw(cx, &root);
        let pick = root.widget(cx, ids!(pick));
        (root, pick, target)
    }

    fn window() -> Rect {
        Rect { pos: DVec2::default(), size: SIZE }
    }

    type Page = fn(&mut Cx, usize) -> (WidgetRef, WidgetRef, Target);

    /// A list whose rows fit the window draws every row as it always did:
    /// the list is as tall as its rows, nothing scrolls and no bar shows.
    #[test]
    fn a_list_that_fits_draws_every_row_as_before() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let (root, pick, mut target) = low_page(&mut cx, 5);
            open(&mut cx, &root, &pick, &mut target);

            let list = menu_rect(&mut cx, &pick);
            let first = row(&mut cx, &pick, 0);
            let last = row(&mut cx, &pick, 4);
            assert!(inside(first, list) && inside(last, list), "the list {list:?} does not hold all its rows");
            assert!(inside(list, window()), "the list {list:?} left the window");
            let shown = extent(&mut cx, &pick);
            assert!(shown.total.y <= shown.visible.y + 0.5, "a list that fits scrolls: {shown:?}");
            let bar = menu(&mut cx, &pick, |cx, menu| menu.scroll_bars().bar_areas()[1].rect(cx));
            assert!(bar.size.y == 0.0, "a list that fits shows a bar {bar:?}");
        });
    }

    /// Sixty rows in a dropdown near the bottom edge, with no cap of its
    /// own: the list stays inside the window, taller rows than the window
    /// holds scroll inside it, and the wheel and the keys both reach the last
    /// row, which Return then chooses. A list hung below its control goes
    /// over it instead, since there is no room under it.
    fn a_long_list_near_the_bottom_edge(below: bool, page: Page) {
        crate::on_test_cx(move || {
            let mut cx = crate::checkout_test_cx();
            let (root, pick, mut target) = page(&mut cx, 60);
            let face = pick.area().rect(&cx);
            assert!(
                face.pos.y + face.size.y > SIZE.y - 60.0,
                "the control {face:?} is not near the bottom edge"
            );
            if below {
                pick.borrow_mut::<DropDown>().unwrap().popup_menu_position = PopupMenuPosition::BelowInput;
            }
            open(&mut cx, &root, &pick, &mut target);

            let list = menu_rect(&mut cx, &pick);
            assert!(list.size.y > 0.0 && inside(list, window()), "the list {list:?} left the window");
            let shown = extent(&mut cx, &pick);
            assert!(shown.total.y > shown.visible.y, "sixty rows do not scroll: {shown:?}");
            if below {
                let face = pick.area().rect(&cx);
                assert!(
                    list.pos.y + list.size.y <= face.pos.y + 0.01,
                    "the list {list:?} hangs below a control {face:?} with no room under it"
                );
            }
            assert!(!inside(row(&mut cx, &pick, 59), list), "the last row shows before any scroll");

            // The wheel, all the way down.
            let over_list = list.pos + list.size * 0.5;
            let chosen = send(&mut cx, &root, &pick, &[wheel(over_list, 100_000.0)]);
            assert!(chosen.is_empty(), "the wheel chose {chosen:?}");
            target.draw(&mut cx, &root);
            assert_eq!(menu_rect(&mut cx, &pick), list, "the list moved instead of its rows");
            let last = row(&mut cx, &pick, 59);
            assert!(inside(last, list), "the wheel did not bring the last row {last:?} into the list {list:?}");

            // The keys: Home back to the first row, End down to the last.
            cx.set_key_focus(pick.area());
            cx.action(());
            cx.handle_actions();
            let chosen = send(&mut cx, &root, &pick, &[key(KeyCode::Home)]);
            assert!(chosen.is_empty() && is_open(&pick), "Home chose {chosen:?} or shut the list");
            target.draw(&mut cx, &root);
            assert!(inside(row(&mut cx, &pick, 0), list), "Home did not bring the first row into view");
            assert!(!inside(row(&mut cx, &pick, 59), list), "Home left the last row in view");
            let chosen = send(&mut cx, &root, &pick, &[key(KeyCode::End)]);
            assert!(chosen.is_empty() && is_open(&pick), "End chose {chosen:?} or shut the list");
            target.draw(&mut cx, &root);
            assert_eq!(menu_rect(&mut cx, &pick), list, "the keys moved the list");
            assert!(inside(row(&mut cx, &pick, 59), list), "End did not bring the last row into view");
            let chosen = send(&mut cx, &root, &pick, &[key(KeyCode::ReturnKey)]);
            assert_eq!(chosen, vec![59], "Return chose another row than the one the keys were on");
            assert!(!is_open(&pick), "Return left the list open");
        });
    }

    #[test]
    fn a_long_list_on_its_chosen_row_near_the_bottom_edge_stays_in_the_window() {
        a_long_list_near_the_bottom_edge(false, low_page);
    }

    #[test]
    fn a_long_list_below_a_control_near_the_bottom_edge_opens_over_it() {
        a_long_list_near_the_bottom_edge(true, low_page);
    }

    #[test]
    fn a_long_list_in_a_panel_aligned_to_the_bottom_stays_in_the_window() {
        a_long_list_near_the_bottom_edge(false, aligned_low_page);
    }

    #[test]
    fn a_long_list_below_a_control_in_a_panel_aligned_to_the_bottom_opens_over_it() {
        a_long_list_near_the_bottom_edge(true, aligned_low_page);
    }

    /// A desktop draws each window in a pass that starts at the window: a long list stays in
    /// the window it belongs to, not in as much room at the desktop's corner.
    #[test]
    fn a_long_list_in_a_hosted_window_stays_in_that_window() {
        crate::on_test_cx(|| {
            for position in [PopupMenuPosition::OnSelected, PopupMenuPosition::BelowInput] {
                let mut cx = crate::checkout_test_cx();
                let (root, pick, mut target) = low_page(&mut cx, 60);
                target.shows = Rect { pos: dvec2(0.0, 250.0), size: dvec2(400.0, 350.0) };
                pick.borrow_mut::<DropDown>().unwrap().popup_menu_position = position;
                open(&mut cx, &root, &pick, &mut target);
                let list = menu_rect(&mut cx, &pick);
                assert!(list.size.y > 200.0 && inside(list, target.shows), "the list {list:?} left {:?}", target.shows);
                assert!(inside(row(&mut cx, &pick, 0), list), "the first row is out of reach");
            }
        });
    }

    /// Opening brings the chosen row into view, however far down it is. In
    /// the open list an arrow key moves to the next row and brings it into
    /// view without choosing it; Return chooses it and shuts the list, and
    /// the next opening brings it into view, from wherever the list was left.
    #[test]
    fn opening_a_capped_list_brings_the_chosen_row_into_view() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let (root, pick, mut target) = page(&mut cx);
            pick.as_drop_down().set_selected_item(&mut cx, 80);
            target.draw(&mut cx, &root);
            open(&mut cx, &root, &pick, &mut target);

            let list = menu_rect(&mut cx, &pick);
            let chosen = row(&mut cx, &pick, 80);
            assert!(inside(chosen, list), "the chosen row {chosen:?} is not in the list {list:?}");
            assert!(
                inside(list, Rect { pos: DVec2::default(), size: SIZE }),
                "the list {list:?} left the window"
            );

            // Wheel the list to the top, away from the chosen row, then move
            // the choice with the keyboard.
            let over_list = list.pos + list.size * 0.5;
            send(&mut cx, &root, &pick, &[wheel(over_list, -100_000.0)]);
            target.draw(&mut cx, &root);
            assert!(!inside(row(&mut cx, &pick, 80), menu_rect(&mut cx, &pick)), "the wheel left the chosen row in view");
            cx.set_key_focus(pick.area());
            cx.action(());
            cx.handle_actions();
            let chosen = send(&mut cx, &root, &pick, &[key(KeyCode::ArrowDown)]);
            assert!(chosen.is_empty(), "an arrow key in the open list chose {chosen:?}");
            assert!(is_open(&pick), "an arrow key shut the list");
            target.draw(&mut cx, &root);
            let keyed = row(&mut cx, &pick, 81);
            assert!(inside(keyed, menu_rect(&mut cx, &pick)), "the row the key moved to {keyed:?} is not in view");
            let chosen = send(&mut cx, &root, &pick, &[key(KeyCode::ReturnKey)]);
            assert_eq!(chosen, vec![81], "Return chose the row the key moved to");
            assert!(!is_open(&pick), "Return shut the list");
            target.draw(&mut cx, &root);

            open(&mut cx, &root, &pick, &mut target);
            let list = menu_rect(&mut cx, &pick);
            let chosen = row(&mut cx, &pick, 81);
            assert!(inside(chosen, list), "reopened, the chosen row {chosen:?} is not in the list {list:?}");

            // And back up: a row above the view is brought down into it.
            pick.borrow_mut::<DropDown>().unwrap().set_closed(&mut cx);
            pick.as_drop_down().set_selected_item(&mut cx, 3);
            target.draw(&mut cx, &root);
            open(&mut cx, &root, &pick, &mut target);
            let list = menu_rect(&mut cx, &pick);
            let chosen = row(&mut cx, &pick, 3);
            assert!(inside(chosen, list), "the chosen row {chosen:?} above the view is not in the list {list:?}");
        });
    }

    /// A drag on the scroll bar scrolls the list, though the dropdown holds
    /// the pointer while its list is open. The press is the bar's: no row
    /// under it is chosen, and the list stays open.
    #[test]
    fn a_drag_on_the_bar_scrolls_a_capped_list() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let (root, pick, mut target) = page(&mut cx);
            open(&mut cx, &root, &pick, &mut target);
            assert!(cx.sweep_lock_area().is_some(), "the open list holds the pointer");

            let bar = menu(&mut cx, &pick, |cx, menu| menu.scroll_bars().bar_areas()[1].rect(cx));
            assert!(bar.size.x > 0.0 && bar.size.y > 0.0, "no scroll bar was drawn");
            let from = dvec2(bar.pos.x + bar.size.x * 0.5, bar.pos.y + 5.0);
            let to = from + dvec2(0.0, 60.0);
            cx.fingers.first_mouse_button = Some((MouseButton::PRIMARY, WINDOW));
            let chosen = send(&mut cx, &root, &pick, &[press(from), drag(to), release(to)]);
            cx.fingers.first_mouse_button = None;

            assert!(chosen.is_empty(), "the drag chose {chosen:?}");
            assert!(extent(&mut cx, &pick).pos.y > 0.0, "the drag on the bar did not scroll the list");
            assert!(is_open(&pick), "the drag shut the list");
            assert!(cx.sweep_lock_area().is_some(), "the list let go of the pointer");
        });
    }
