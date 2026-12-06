    use super::*;
    use crate::makepad_draw::cx_draw::CxDraw;
    use std::ops::Range;

    const PANE: DVec2 = dvec2(300.0, 120.0);

    /// A real list of 20px rows, which draws any skipped row it's asked for at zero size,
    /// like [`PortalList::set_skipped_ranges()`] says to.
    struct Rows {
        root: WidgetRef,
        pass: DrawPass,
        draw_list: DrawList2d,
        len: usize,
        skipped: Vec<Range<usize>>,
        undrawn: Option<usize>,
        /// The rows the host drew on the last pass, in order.
        drawn: Vec<usize>,
    }

    impl Rows {
        fn new(cx: &mut Cx, len: usize, skipped: Vec<Range<usize>>) -> Self {
            let root = cx.with_vm(|vm| {
                let value = crate::script_eval!(vm, {
                    use mod.prelude.widgets.*
                    use mod.widgets.*
                    View{
                        width: Fill height: Fill flow: Down
                        list := PortalList{
                            width: Fill height: Fill flow: Down
                            selectable: false
                            Row := View{width: Fill height: 20. show_bg: true}
                            Skipped := View{width: Fill height: 0.}
                        }
                    }
                });
                WidgetRef::script_from_value(vm, value)
            });
            let mut rows = Rows {
                root, pass: DrawPass::new(cx), draw_list: DrawList2d::new(cx),
                len, skipped, undrawn: None, drawn: Vec::new(),
            };
            for _ in 0..3 {
                rows.draw(cx);
            }
            rows
        }

        fn draw(&mut self, cx: &mut Cx) {
            self.pass.set_size(cx, PANE);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&self.pass, None);
            self.draw_list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(PANE, Layout::flow_down());
            let mut scope = Scope::empty();
            self.drawn.clear();
            while let Some(step) = self.root.draw_walk(&mut cx2d, &mut scope, Walk::fill()).step() {
                if let Some(mut list) = step.borrow_mut::<PortalList>() {
                    list.set_item_range(&mut cx2d, 0, self.len);
                    list.set_skipped_ranges(&self.skipped);
                    while let Some(id) = list.next_visible_item(&mut cx2d) {
                        if id >= self.len || self.undrawn == Some(id) {
                            continue;
                        }
                        let template = if self.skipped.iter().any(|range| range.contains(&id)) { id!(Skipped) } else { id!(Row) };
                        list.item(&mut cx2d, id, template).draw_all(&mut cx2d, &mut Scope::empty());
                        self.drawn.push(id);
                    }
                }
            }
            cx2d.end_pass_sized_turtle();
            self.draw_list.end(&mut cx2d);
            cx2d.end_pass(&self.pass);
        }

        fn list(&self, cx: &Cx) -> PortalListRef {
            self.root.portal_list(cx, ids!(list))
        }

        /// Returns the list's first item and scroll offset.
        fn place(&self, cx: &Cx) -> (usize, f64) {
            let list = self.list(cx);
            let list = list.borrow().unwrap();
            (list.first_id(), list.first_scroll())
        }

        fn show_filler_rows(&self, cx: &Cx) {
            self.list(cx).borrow_mut().unwrap().filler_rows = true;
        }

        /// Returns whether the last draw put down any filler rows.
        fn drew_filler(&self, cx: &Cx) -> bool {
            self.list(cx).borrow().unwrap().filler.draw_super.draw_vars.area.is_valid(cx)
        }
    }

    /// Asking to keep a row that's already showing holds the list still, even past skipped items,
    /// and so does asking for a skipped item whose range starts right after a row that's showing.
    #[test]
    fn keeping_a_row_on_screen_past_skipped_items_holds_the_list_still() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let mut rows = Rows::new(&mut cx, 40, vec![3..20]);
            assert_eq!(rows.drawn, [0, 1, 2, 20, 21, 22, 23]);
            let before = rows.place(&cx);
            for index in [21, 10] {
                rows.list(&cx).keep_index_visible(&mut cx, index);
                rows.draw(&mut cx);
                rows.draw(&mut cx);
                assert_eq!(rows.place(&cx), before, "keeping row {index} moved the list");
            }
        });
    }

    /// A row brought back on screen gets its lead in drawn rows, skipping over skipped items.
    #[test]
    fn keeping_a_row_off_screen_counts_drawn_rows_past_skipped_items() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            // Over the top: the row above row 20 is row 2, since 3..20 are skipped.
            let mut rows = Rows::new(&mut cx, 60, vec![3..20]);
            rows.list(&cx).set_first_id_and_scroll(40, 0.0);
            rows.draw(&mut cx);
            rows.draw(&mut cx);
            rows.list(&cx).keep_index_visible(&mut cx, 20);
            rows.draw(&mut cx);
            rows.draw(&mut cx);
            assert_eq!(rows.place(&cx).0, 2);
            // Over the bottom: row 50 lands near the bottom, same as it would without anything skipped.
            let mut rows = Rows::new(&mut cx, 80, vec![30..50]);
            rows.list(&cx).keep_index_visible(&mut cx, 50);
            rows.draw(&mut cx);
            rows.draw(&mut cx);
            assert_eq!(rows.list(&cx).drawn_slot(50), Some(DrawnSlot { start: 100.0, size: 20.0 }));
        });
    }

    /// A short list whose last item is skipped (so drawn at zero size) still gets its filler rows,
    /// including on the draw where a group at its end collapses under its first item.
    #[test]
    fn filler_rows_show_under_a_skipped_last_row() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let mut rows = Rows::new(&mut cx, 4, vec![]);
            rows.show_filler_rows(&cx);
            rows.draw(&mut cx);
            assert!(rows.drew_filler(&cx), "no filler without anything skipped");

            let mut rows = Rows::new(&mut cx, 10, vec![4..10]);
            rows.show_filler_rows(&cx);
            rows.draw(&mut cx);
            assert!(rows.drew_filler(&cx), "no filler under a skipped last row");

            let mut rows = Rows::new(&mut cx, 10, vec![]);
            rows.show_filler_rows(&cx);
            rows.list(&cx).set_first_id_and_scroll(5, 0.0);
            for _ in 0..3 {
                rows.draw(&mut cx);
            }
            rows.skipped = vec![4..10];
            rows.draw(&mut cx);
            assert!(rows.drew_filler(&cx), "no filler on the draw where the group collapsed");
        });
    }

    /// Each drawn row's slot is where the draw put it, and passing its start back to
    /// `set_first_id_and_scroll()` keeps the row right there.
    #[test]
    fn drawn_slots_are_where_rows_got_drawn() {
        crate::on_test_cx(|| {
            let mut cx = crate::checkout_test_cx();
            let mut rows = Rows::new(&mut cx, 40, vec![3..20]);
            let list = rows.list(&cx);
            assert_eq!(list.drawn_slot(2), Some(DrawnSlot { start: 40.0, size: 20.0 }));
            assert_eq!(list.drawn_slot(10), None, "a skipped item in the middle doesn't get drawn");
            assert_eq!(list.drawn_slot(20), Some(DrawnSlot { start: 60.0, size: 20.0 }));
            assert_eq!(list.drawn_slot(30), None, "nothing below the viewport gets drawn");

            list.set_first_id_and_scroll(21, -5.0);
            rows.draw(&mut cx);
            let slot = list.drawn_slot(22).unwrap();
            assert_eq!(slot, DrawnSlot { start: 15.0, size: 20.0 });
            list.set_first_id_and_scroll(22, slot.start);
            rows.draw(&mut cx);
            assert_eq!(list.drawn_slot(22), Some(slot));
            assert_eq!(list.drawn_slot(21), Some(DrawnSlot { start: -5.0, size: 20.0 }));

            // A skipped item the list still asks for (here, the last one) takes up no room.
            let rows = Rows::new(&mut cx, 10, vec![4..10]);
            assert_eq!(rows.list(&cx).drawn_slot(9), Some(DrawnSlot { start: 80.0, size: 0.0 }));

            let mut rows = Rows::new(&mut cx, 2, vec![]);
            let list = rows.list(&cx);
            assert_eq!(list.drawn_slot(0), Some(DrawnSlot { start: 0.0, size: 20.0 }));
            assert_eq!(list.drawn_slot(1), Some(DrawnSlot { start: 20.0, size: 20.0 }));
            assert_eq!(list.drawn_slot(2), None, "the probe past the end drew nothing");
            rows.len = 3;
            list.borrow_mut().unwrap().set_item_range(&mut cx, 0, rows.len);
            assert_eq!(list.drawn_slot(2), None, "an appended row has no slot until drawn");
            rows.draw(&mut cx);
            assert_eq!(list.drawn_slot(2), Some(DrawnSlot { start: 40.0, size: 20.0 }));

            rows.undrawn = Some(2);
            list.set_first_id_and_scroll(2, 0.0);
            rows.draw(&mut cx);
            assert_eq!(list.drawn_slot(2), None, "the host skipped the anchor");
            assert_eq!(list.drawn_slot(0), Some(DrawnSlot { start: 0.0, size: 20.0 }));
            assert_eq!(list.drawn_slot(1), Some(DrawnSlot { start: 20.0, size: 20.0 }));
            assert!(!list.is_at_end(), "the last row drew nothing");

            let rows = Rows::new(&mut cx, 0, vec![]);
            let list = rows.list(&cx);
            assert_eq!(list.drawn_slot(0), None);
            assert!(!list.is_at_end());
            assert!(!list.is_filling_viewport());
        });
    }
