    fn test_cx() -> crate::PooledCx {
        crate::checkout_test_cx()
    }
    use super::*;
    #[allow(unused_imports)]
    use crate::{
        animator::AnimatorImpl,
        event::{DigitId, FingerCancelEvent, ScrollPhase, TouchState, TAP_COUNT_DISTANCE},
        makepad_draw::*,
        widget::*,
    };
    use crate::event::ScrollEvent;
    use crate::makepad_draw::cx_draw::CxDraw;
    use std::cell::Cell;

    // Deltas are positive toward the start: a wheel rolled up.
    const UP: f64 = 60.0;
    const DOWN: f64 = -60.0;

    /// `scan:` is a list's own property: a list that names its collect-run rows loads without a
    /// script error.
    #[test]
    fn a_list_naming_its_scan_rows_loads_without_a_script_error() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        cx.with_vm(|vm| {
            // Registering the library is every other widget's business too.
            let _ = vm.take_errors();
            vm.capture_errors();
            let _ = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    list := PortalList{
                        scan: [@Header, @Row]
                        Header := Label{text: "header"}
                        Row := Label{text: "row"}
                    }
                }
            });
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "{errors:#?}");
        });
        });
    }

    /// A splice preserves surviving ids and heights, estimates new rows, and clips skipped ranges.
    #[test]
    fn a_splice_keeps_heights_and_ids_around_it() {
        for (kind, removed, added, expected) in [
            ("insert", 0, 3, [Some(1), Some(5), Some(6), Some(7)]),
            ("removal", 2, 0, [Some(1), None, None, Some(2)]),
            ("replacement", 2, 3, [Some(1), None, None, Some(5)]),
        ] {
            for (id, expected) in (1..=4).zip(expected) {
                assert_eq!(spliced_id(id, 2, removed, added), expected, "{kind}: remap id {id} before, inside or after the cut");
            }
        }

        let mut tree = HeightTree::new(6, 30.0);
        for (i, height) in [11.0, 22.0, 33.0, 44.0, 55.0, 66.0].into_iter().enumerate() {
            tree.update(i, height);
        }
        tree.splice(2, 1, 3);
        assert_eq!(tree.size, 8, "replacement size");
        let heights = [11.0, 22.0, 30.0, 30.0, 30.0, 44.0, 55.0, 66.0];
        for (i, height) in heights.into_iter().enumerate() {
            assert_eq!(tree.point_query(i), height, "replacement height at {i}: survivors keep heights and new rows use the default");
            assert_eq!(tree.measured[i], !(2..5).contains(&i), "replacement measured flag at {i}");
            assert_eq!(tree.prefix_sum(i), heights[..=i].iter().sum::<f64>(), "replacement prefix sum at {i}");
        }
        assert_eq!(tree.total(), heights.iter().sum::<f64>(), "replacement total");
        tree.splice(1, 6, 0);
        assert_eq!(tree.size, 2, "middle removal size");
        for (i, height) in [11.0, 66.0].into_iter().enumerate() {
            assert_eq!(tree.point_query(i), height, "middle removal survivor height at {i}");
            assert!(tree.measured[i], "middle removal survivor measured flag at {i}");
        }
        assert_eq!(tree.prefix_sum(0), 11.0, "middle removal first prefix");
        assert_eq!(tree.prefix_sum(1), 77.0, "middle removal last prefix");
        assert_eq!(tree.total(), 77.0, "middle removal total");

        let mut empty = HeightTree::new(0, 30.0);
        empty.splice(0, 0, 2);
        assert_eq!(empty.size, 2, "empty tree insertion size");
        for i in 0..2 {
            assert_eq!(empty.point_query(i), empty.default_height, "empty tree inserted height at {i}");
            assert!(!empty.measured[i], "empty tree inserted measured flag at {i}");
            assert_eq!(empty.prefix_sum(i), (i + 1) as f64 * empty.default_height, "empty tree inserted prefix at {i}");
        }
        assert_eq!(empty.total(), 60.0, "empty tree inserted total");

        let mut skipped = SkippedRanges(vec![1..3, 4..7, 8..9, 10..12, 14..16]);
        skipped.splice(5, 6, 2);
        assert_eq!(skipped.0[0], 1..3, "skipped range before splice stays");
        assert_eq!(skipped.0[1], 4..5, "skipped overlap clips to the cut");
        assert_eq!(skipped.0[2], 7..8, "skipped surviving suffix shifts past new rows");
        assert_eq!(skipped.0[3], 10..12, "skipped range after splice shifts");
        assert_eq!(skipped.0.len(), 4, "wholly removed skipped range disappears");
        let mut spanning = SkippedRanges(vec![1..8]);
        spanning.splice(3, 2, 2);
        assert_eq!(spanning.0, vec![1..3, 5..8], "new rows inside a skipped range remain unskipped");
    }

    /// Between its edges a list keeps every wheel, whichever way it rolls, so
    /// the page around it stays put.
    #[test]
    fn a_list_between_its_edges_keeps_the_wheel_both_ways() {
        crate::on_test_cx(|| {
        assert!(list_keeps_scroll_delta(UP, false, false, false));
        assert!(list_keeps_scroll_delta(DOWN, false, false, false));
        });
    }

    /// At the top, a wheel rolled up has nowhere to take the list and goes on
    /// to the page; rolled down it still moves the list and stays.
    #[test]
    fn at_the_top_only_the_wheel_toward_the_top_passes_on() {
        crate::on_test_cx(|| {
        assert!(!list_keeps_scroll_delta(UP, true, false, false));
        assert!(list_keeps_scroll_delta(DOWN, true, false, false));
        });
    }

    /// The same at the bottom, the other way round.
    #[test]
    fn at_the_bottom_only_the_wheel_toward_the_bottom_passes_on() {
        crate::on_test_cx(|| {
        assert!(!list_keeps_scroll_delta(DOWN, false, true, false));
        assert!(list_keeps_scroll_delta(UP, false, true, false));
        });
    }

    /// A list whose rows all fit rests on both edges and never scrolls, so
    /// it takes no wheel from the page it sits on.
    #[test]
    fn a_list_that_fits_passes_every_wheel_on() {
        crate::on_test_cx(|| {
        assert!(!list_keeps_scroll_delta(UP, true, true, false));
        assert!(!list_keeps_scroll_delta(DOWN, true, true, false));
        });
    }

    /// A rubber band past an edge is the list moving: a stretch showing keeps
    /// the delta even at that edge.
    #[test]
    fn a_rubber_band_keeps_what_it_stretches_by() {
        crate::on_test_cx(|| {
        assert!(list_keeps_scroll_delta(UP, true, true, true));
        assert!(list_keeps_scroll_delta(DOWN, true, true, true));
        });
    }

    /// No delta along the list's axis is nothing to keep: the other axis of
    /// the same event stays free for a scroll view that runs across it.
    #[test]
    fn no_delta_is_never_kept() {
        crate::on_test_cx(|| {
        assert!(!list_keeps_scroll_delta(0.0, false, false, false));
        assert!(!list_keeps_scroll_delta(0.0, false, false, true));
        });
    }

    // A list showing five rows from row 10, i.e. rows 10 to 14.
    const FIRST: usize = 10;
    const WINDOW: usize = 5;
    /// One row of daylight between a recalled row and the edge it came over.
    const LEAD: usize = 1;

    /// [`first_id_keeping_index_visible`] for a list with nothing skipped, whose
    /// window of `window` rows from `first` ends at row `first + window - 1`.
    fn keep_without_skips(index: usize, first: usize, window: usize, range_start: usize, lead: usize) -> Option<usize> {
        let last = (first + window).checked_sub(1).filter(|_| window > 0);
        first_id_keeping_index_visible(index, first, window, last, range_start, lead, |id| id - 1)
    }

    /// Skipped items leave gaps in the ids on screen: rows 10, 11, 12, 30, 31 show
    /// with 13..30 skipped. A row in the gap or after it is showing, and the lead
    /// and the window are counted in drawn rows, not ids.
    #[test]
    fn keeping_a_row_counts_drawn_rows_past_skipped_items() {
        crate::on_test_cx(|| {
        let skipped = 13..30;
        let prev = |id: usize| {
            let prev = id - 1;
            if skipped.contains(&prev) { skipped.start - 1 } else { prev }
        };
        // Showing, after the gap and inside it.
        assert_eq!(first_id_keeping_index_visible(31, FIRST, WINDOW, Some(31), 0, LEAD, prev), None);
        assert_eq!(first_id_keeping_index_visible(20, FIRST, WINDOW, Some(31), 0, LEAD, prev), None);
        // Off the end, just past the window: 32 lands one row up from the bottom, after 12, 30 and 31.
        assert_eq!(first_id_keeping_index_visible(32, FIRST, WINDOW, Some(31), 0, LEAD, prev), Some(12));
        // Off the start, from further down: the lead above 30 is row 12, not skipped row 29.
        assert_eq!(first_id_keeping_index_visible(30, 40, WINDOW, Some(44), 0, LEAD, prev), Some(12));
        });
    }

    /// Asking for a row that is already showing is not a scroll request: the
    /// list holds exactly where it is, wherever in the window the row sits.
    #[test]
    fn a_row_already_on_screen_holds_the_list_still() {
        crate::on_test_cx(|| {
        for index in FIRST..FIRST + WINDOW {
            assert_eq!(
                keep_without_skips(index, FIRST, WINDOW, 0, LEAD),
                None,
                "the list moved for row {index}, which was already showing"
            );
        }
        });
    }

    /// A row that went off the top comes back with the lead above it, so it
    /// isn't pinned to the very edge.
    #[test]
    fn a_row_off_the_top_comes_back_short_of_the_top() {
        crate::on_test_cx(|| {
        assert_eq!(
            keep_without_skips(3, FIRST, WINDOW, 0, LEAD),
            Some(2)
        );
        assert_eq!(
            keep_without_skips(9, FIRST, WINDOW, 0, 3),
            Some(6)
        );
        });
    }

    /// The same off the bottom: the row lands one row up from the end of the
    /// window rather than half off it.
    #[test]
    fn a_row_off_the_bottom_comes_back_short_of_the_bottom() {
        crate::on_test_cx(|| {
        let first = keep_without_skips(20, FIRST, WINDOW, 0, LEAD).unwrap();
        assert_eq!(first, 17);
        // 17..22 shows the row with one row after it.
        assert!(first <= 20 && 20 < first + WINDOW);
        assert_eq!(20 - first + LEAD, WINDOW - 1);
        });
    }

    /// The lead is daylight, not a promise: near the start of the range there
    /// is none to be had, and the list stops at the first row it has.
    #[test]
    fn the_lead_never_runs_past_the_start_of_the_range() {
        crate::on_test_cx(|| {
        assert_eq!(
            keep_without_skips(0, FIRST, WINDOW, 0, LEAD),
            Some(0)
        );
        assert_eq!(
            keep_without_skips(5, FIRST, WINDOW, 5, LEAD),
            Some(5)
        );
        });
    }

    /// A window with no room for the lead still shows the row itself: the row
    /// is the request, the lead is the manners.
    #[test]
    fn a_window_too_short_for_the_lead_still_shows_the_row() {
        crate::on_test_cx(|| {
        assert_eq!(
            keep_without_skips(20, FIRST, 1, 0, LEAD),
            Some(20)
        );
        assert_eq!(
            keep_without_skips(20, FIRST, 2, 0, 4),
            Some(20)
        );
        });
    }

    /// A list that drew nothing has no window to judge against, so the row is
    /// off screen by definition and comes back at the start of one.
    #[test]
    fn a_list_that_drew_nothing_brings_the_row_to_its_start() {
        crate::on_test_cx(|| {
        assert_eq!(
            keep_without_skips(FIRST, FIRST, 0, 0, LEAD),
            Some(FIRST - LEAD)
        );
        });
    }

    /// A short list resting at its start leaves its gap after the last row,
    /// and the ruling runs on past it.
    #[test]
    fn a_list_resting_at_its_start_rules_the_gap_after_its_last_row() {
        crate::on_test_cx(|| {
        assert_eq!(
            filler_band(true, 0.0, 80.0, 120.0),
            Some(FillerBand {
                origin: 80.0,
                gap: 40.0,
                step: 1
            })
        );
        });
    }

    /// A short list resting at its end leaves the gap at the other edge, so
    /// the ruling runs back before the first row instead.
    #[test]
    fn a_list_resting_at_its_end_rules_the_gap_before_its_first_row() {
        crate::on_test_cx(|| {
        assert_eq!(
            filler_band(false, 40.0, 120.0, 120.0),
            Some(FillerBand {
                origin: 40.0,
                gap: 40.0,
                step: -1
            })
        );
        });
    }

    /// Rows that reach the edge leave nothing to rule, whichever edge the list
    /// rests on — and neither does a sliver too thin to be a row.
    #[test]
    fn rows_that_fill_the_viewport_leave_nothing_to_rule() {
        crate::on_test_cx(|| {
        assert_eq!(filler_band(true, 0.0, 120.0, 120.0), None);
        assert_eq!(filler_band(false, 0.0, 120.0, 120.0), None);
        assert_eq!(filler_band(true, 0.0, 119.7, 120.0), None);
        });
    }

    /// The gap takes whole rows at the pitch of the row it continues, and the
    /// last one takes what is left over.
    #[test]
    fn whole_rows_fill_the_gap_and_the_last_one_takes_what_is_left() {
        crate::on_test_cx(|| {
        assert_eq!(
            filler_run(45.0, 20.0, MAX_FILLER_ROWS),
            FillerRun {
                rows: 3,
                last: 5.0
            }
        );
        assert_eq!(
            filler_run(40.0, 20.0, MAX_FILLER_ROWS),
            FillerRun {
                rows: 2,
                last: 20.0
            }
        );
        });
    }

    /// A gap shorter than one row is one clamped row: that sliver is the top
    /// of the row the list would have drawn next, and leaving it blank is the
    /// ragged edge the ruling is there to remove.
    #[test]
    fn a_gap_shorter_than_a_row_is_one_clamped_row() {
        crate::on_test_cx(|| {
        assert_eq!(
            filler_run(5.0, 20.0, MAX_FILLER_ROWS),
            FillerRun {
                rows: 1,
                last: 5.0
            }
        );
        });
    }

    /// Nothing is ruled without a gap and a row height to rule it by, and a
    /// number that isn't one rules nothing either.
    #[test]
    fn a_row_with_no_height_rules_nothing() {
        crate::on_test_cx(|| {
        let none = FillerRun {
            rows: 0,
            last: 0.0,
        };
        assert_eq!(filler_run(40.0, 0.0, MAX_FILLER_ROWS), none);
        assert_eq!(filler_run(0.0, 20.0, MAX_FILLER_ROWS), none);
        assert_eq!(filler_run(0.2, 20.0, MAX_FILLER_ROWS), none);
        assert_eq!(filler_run(f64::NAN, 20.0, MAX_FILLER_ROWS), none);
        assert_eq!(filler_run(40.0, f64::NAN, MAX_FILLER_ROWS), none);
        assert_eq!(filler_run(40.0, 20.0, 0), none);
        });
    }

    /// However thin the rows, one draw only ever puts so many of them down;
    /// the rest would be off the far edge anyway.
    #[test]
    fn the_run_of_rows_is_capped() {
        crate::on_test_cx(|| {
        assert_eq!(
            filler_run(1000.0, 1.0, 8),
            FillerRun {
                rows: 8,
                last: 1.0
            }
        );
        assert_eq!(filler_run(f64::INFINITY, 1.0, 8).rows, 8);
        });
    }

    /// The striping carries on from the row it continues, forwards past the
    /// last row and backwards before the first.
    #[test]
    fn the_striping_carries_on_from_the_row_it_continues() {
        crate::on_test_cx(|| {
        assert_eq!(filler_alternate(4, 1), 1.0);
        assert_eq!(filler_alternate(4, 2), 0.0);
        assert_eq!(filler_alternate(5, 1), 0.0);
        assert_eq!(filler_alternate(0, -1), 1.0);
        assert_eq!(filler_alternate(0, -2), 0.0);
        });
    }

    /// Drag-to-scroll asks one question at the press: does a control hold the
    /// mouse? A mouse press one holds is that control's — the operator's rule,
    /// and the bug it was written for: dragging a slider's thumb also drag-
    /// scrolled the rack the slider sits in.
    #[test]
    fn a_mouse_press_a_control_holds_starts_no_drag_scroll() {
        crate::on_test_cx(|| {
        assert!(!press_starts_drag_scroll(true, true, true, false, true));
        assert!(press_starts_drag_scroll(true, true, true, false, false));
        });
    }

    /// The one exemption: a TOUCH that lands on a control still scrolls the
    /// list under it, the way every native list behaves. `is_mouse_held_outside`
    /// ignores touch captures, so this is about the finger's own press.
    #[test]
    fn a_touch_scrolls_the_list_even_from_a_control() {
        crate::on_test_cx(|| {
        assert!(press_starts_drag_scroll(true, true, true, true, true));
        });
    }

    /// The list's own three conditions still each veto a drag on their own,
    /// whoever holds the mouse.
    #[test]
    fn a_drag_scroll_still_needs_the_lists_own_leave() {
        crate::on_test_cx(|| {
        assert!(!press_starts_drag_scroll(false, true, true, true, false));
        assert!(!press_starts_drag_scroll(true, false, true, true, false));
        assert!(!press_starts_drag_scroll(true, true, false, true, false));
        });
    }

    /// Asked again on every move: a control that takes the pointer after the
    /// drag began ends it, and a finger's drag is never ended this way.
    #[test]
    fn a_drag_scroll_stands_down_the_move_a_control_takes_the_mouse() {
        crate::on_test_cx(|| {
        assert!(drag_scroll_stands_down(false, true));
        assert!(!drag_scroll_stands_down(false, false));
        assert!(!drag_scroll_stands_down(true, true));
        });
    }

    const PANE: DVec2 = dvec2(300.0, 120.0);

    /// One draw of a widget over the whole pane, in a draw list of its own so
    /// it overlaps whatever else the same pass drew: two widgets whose rects
    /// both contain the press point, the way a slider sits inside a list row.
    /// A separate draw list keeps its own redraw id, so neither draw
    /// invalidates the other's area.
    fn frame_over(
        cx: &mut Cx,
        widget: &mut dyn Widget,
        pass: &DrawPass,
        draw_list: &mut DrawList2d,
    ) {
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


    /// A real list of Button rows, drawn by the list itself, every event
    /// through the list's own dispatch (its forwarding to the rows included).
    struct ButtonRows {
        root: WidgetRef,
        pass: DrawPass,
        draw_list: DrawList2d,
        /// The platform loop's clock for the cancels a claim queues.
        clock: Cell<f64>,
    }

    impl ButtonRows {
        const ROW: f64 = 40.0;

        fn new(cx: &mut Cx) -> Self {
            let root = cx.with_vm(|vm| {
                let value = crate::script_eval!(vm, {
                    use mod.prelude.widgets.*
                    use mod.widgets.*
                    View{
                        width: Fill height: Fill flow: Down
                        list := PortalList{
                            width: Fill height: Fill flow: Down
                            drag_scrolling: true
                            capture_overload: true
                            selectable: false
                            Row := Button{width: Fill height: 40. text: "row"}
                            Nested := View{width: Fill height: 40. open := Button{width: Fill height: Fill}}
                            Field := TextInput{width: Fill height: 40.}
                        }
                    }
                });
                WidgetRef::script_from_value(vm, value)
            });
            let mut rows = ButtonRows { root, pass: DrawPass::new(cx), draw_list: DrawList2d::new(cx), clock: Cell::new(1000.0) };
            for _ in 0..3 {
                rows.draw(cx);
            }
            rows
        }

        fn draw(&mut self, cx: &mut Cx) {
            self.draw_rows(cx, |_| id!(Row));
        }

        fn draw_rows(&mut self, cx: &mut Cx, template: impl Fn(usize) -> LiveId) {
            self.pass.set_size(cx, PANE);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&self.pass, None);
            self.draw_list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(PANE, Layout::flow_down());
            let mut scope = Scope::empty();
            while let Some(step) = self.root.draw_walk(&mut cx2d, &mut scope, Walk::fill()).step() {
                if let Some(mut list) = step.borrow_mut::<PortalList>() {
                    list.set_item_range(&mut cx2d, 0, 30);
                    while let Some(row) = list.next_visible_item(&mut cx2d) {
                        let item = list.item(&mut cx2d, row, template(row));
                        item.draw_all(&mut cx2d, &mut Scope::empty());
                    }
                }
            }
            cx2d.end_pass_sized_turtle();
            self.draw_list.end(&mut cx2d);
            cx2d.end_pass(&self.pass);
        }

        /// Dispatch through the root, the way the platform loop does: the
        /// event, its touch bookkeeping, then any cancellation a claim queued
        /// during it. True when a row clicked.
        fn send(&self, cx: &mut Cx, event: &Event) -> bool {
            self.send_with(cx, event, &mut |_, _| false)
        }

        /// `send`, with `first` handling each event (the queued cancels
        /// included) before the list does — a control over the list.
        fn send_with(&self, cx: &mut Cx, event: &Event, first: &mut dyn FnMut(&mut Cx, &Event) -> bool) -> bool {
            let mut clicked = self.dispatch(cx, event, first);
            if let Event::TouchUpdate(e) = event {
                cx.fingers.process_touch_update_end(&e.touches);
            }
            self.clock.set(self.clock.get() + 1.0);
            for cancel in cx.fingers.take_pending_cancels(self.clock.get()) {
                clicked |= self.dispatch(cx, &Event::FingerCancel(cancel), first);
            }
            clicked
        }

        fn dispatch(&self, cx: &mut Cx, event: &Event, first: &mut dyn FnMut(&mut Cx, &Event) -> bool) -> bool {
            let mut clicked = first(cx, event);
            let actions = cx.capture_actions(|cx| self.root.handle_event(cx, event, &mut Scope::empty()));
            clicked |= actions.iter().any(|a| {
                matches!(
                    a.as_widget_action().map(|w| w.cast::<crate::button::ButtonAction>()),
                    Some(crate::button::ButtonAction::Clicked(_))
                )
            });
            clicked
        }

        fn list(&self, cx: &Cx) -> PortalListRef {
            self.root.portal_list(cx, ids!(list))
        }

        /// Whether any row the list holds — drawn or recycled — shows pressed.
        fn any_pressed(&self, cx: &Cx) -> bool {
            let list = self.list(cx);
            let list = list.borrow().expect("no list");
            let rows: Vec<WidgetRef> = list
                .items
                .values()
                .map(|item| item.widget.clone())
                .chain(list.reusable_items.values().flatten().map(|item| item.widget.clone()))
                .collect();
            drop(list);
            rows.iter().any(|row| {
                row.borrow::<crate::button::Button>().is_some_and(|b| b.animator_in_state(cx, ids!(hover.down)))
            })
        }

        /// Whether the row the list drew for `row` shows pressed.
        fn pressed(&self, cx: &Cx, row: usize) -> bool {
            let list = self.root.portal_list(cx, ids!(list));
            let list = list.borrow().expect("no list");
            let item = list.items.get(&row).expect("row not drawn").widget.clone();
            let button = item.borrow::<crate::button::Button>().expect("row is not a button");
            button.animator_in_state(cx, ids!(hover.down))
        }
    }

    /// Events visit the items by id whatever slots they hold, and after a change to the items the
    /// kept order is made again, also when their number is the same.
    #[test]
    fn the_event_order_follows_the_live_items() {
        let mut order = Vec::new();
        for ids in [&[7, 2, 9][..], &[7, 2, 9], &[7, 9, 2], &[7, 4, 9], &[7, 4], &[]] {
            sync_event_order(&mut order, ids);
            let mut sorted = ids.to_vec();
            sorted.sort_unstable();
            assert_eq!(order.iter().map(|&(id, _)| id).collect::<Vec<_>>(), sorted);
            assert!(order.iter().all(|&(id, slot)| ids[slot as usize] == id));
        }
    }

    /// The list alone as the root a bare `Cx` hands every event to.
    #[derive(Default)]
    struct MountedList(WidgetRef);

    /// A mouse move that passes the list by hands no item anything, while a press another
    /// widget took holds the button too. The move that leaves still goes in (the hovered
    /// row's hover-out), and a drag that began over the list keeps its moves outside it.
    #[test]
    fn a_move_that_passes_the_list_by_reaches_no_item_unless_a_drag_left_it() {
        use crate::makepad_platform::studio::{RemoteMouseDown, RemoteMouseMove, RemoteMouseUp, StudioToApp};
        // Through the platform loop: its held button and hover cycle around each event.
        let mut cx = Cx::new(Box::new(|cx, event| {
            let list = cx.global::<MountedList>().0.clone();
            list.handle_event(cx, event, &mut Scope::empty());
        }));
        cx.with_vm(crate::script_mod);
        let rows = ButtonRows::new(&mut cx);
        let list = rows.list(&cx);
        // A drag across the rows would scroll a list that drags to scroll.
        list.borrow_mut().unwrap().drag_scrolling = false;
        cx.global::<MountedList>().0 = (*list).clone();
        let row = list.get_item(0).expect("row drawn").1;
        let on_row = row.area().clipped_rect(&cx).center();
        let (outside, far) = (dvec2(PANE.x + 40.0, on_row.y), dvec2(PANE.x + 80.0, on_row.y));
        let hovered = |cx: &Cx| row.borrow::<crate::button::Button>().unwrap().animator_in_state(cx, ids!(hover.on));
        // One mouse message through the loop; answers whether the list handed it to any item.
        let send = |cx: &mut Cx, msg: StudioToApp| {
            list.borrow_mut().unwrap().event_order.clear();
            cx.dispatch_studio_msg(msg, WindowId(1, 1), DVec2::default());
            !list.borrow().unwrap().event_order.is_empty()
        };
        let to = |at: DVec2, time: f64| StudioToApp::MouseMove(RemoteMouseMove { x: at.x, y: at.y, time, ..Default::default() });
        let bits = MouseButton::PRIMARY.bits();
        let down = |at: DVec2, time: f64| StudioToApp::MouseDown(RemoteMouseDown { x: at.x, y: at.y, time, button_raw_bits: bits, ..Default::default() });
        let up = |at: DVec2, time: f64| StudioToApp::MouseUp(RemoteMouseUp { x: at.x, y: at.y, time, button_raw_bits: bits, ..Default::default() });

        assert!(send(&mut cx, to(on_row, 1.0)) && hovered(&cx), "the row under the pointer is not hovered");
        assert!(send(&mut cx, to(outside, 2.0)), "the move that leaves the list must reach its items");
        assert!(!hovered(&cx), "the row the pointer left is still hovered");
        assert!(!send(&mut cx, to(far, 3.0)), "a move that passes the list by reached its items");

        // Another panel's control takes the press and drags across that panel.
        send(&mut cx, down(outside, 4.0));
        assert!(!send(&mut cx, to(far, 4.1)), "another widget's drag reached the list's items");
        send(&mut cx, up(far, 4.2));

        // A press on a row, dragged out of the list.
        send(&mut cx, to(on_row, 5.0));
        send(&mut cx, down(on_row, 5.1));
        assert!(send(&mut cx, to(outside, 5.2)) && send(&mut cx, to(far, 5.3)), "a drag out of the list lost its moves");
        send(&mut cx, up(far, 5.4));
        assert!(!send(&mut cx, to(outside, 6.0)), "after the release a move outside reached the items again");
    }

    #[test]
    fn a_full_row_button_lets_a_right_click_raise_the_lists_context_menu() {
        use crate::button::ButtonWidgetRefExt;
        use crate::makepad_platform::studio::{RemoteMouseDown, RemoteMouseUp, StudioToApp};
        crate::on_test_cx(|| {
            let mut cx = test_cx();
            let mut rows = ButtonRows::new(&mut cx);
            let list = rows.list(&cx);
            list.borrow_mut().unwrap().emit_item_actions = true;
            rows.draw_rows(&mut cx, |row| match row { 1 => id!(Nested), 2 => id!(Field), _ => id!(Row) });
            let window_id = WindowId(1, 1);
            for (n, (row, button, outside)) in [(2, MouseButton::SECONDARY, false), (1, MouseButton::PRIMARY, false),
                (0, MouseButton::SECONDARY, false), (1, MouseButton::SECONDARY, false),
                (0, MouseButton::SECONDARY, true)].into_iter().enumerate() {
                let item = list.get_item(row).unwrap().1;
                let abs = item.area().clipped_rect(&cx).center();
                assert_eq!(list.item_at(&cx, abs), Some(row), "the press hits the intended row");
                let time = n as f64 + 1.0;
                cx.dispatch_studio_msg(StudioToApp::MouseDown(RemoteMouseDown {
                    x: abs.x, y: abs.y, time, button_raw_bits: button.bits(), ..Default::default()
                }), window_id, DVec2::default());
                if outside {
                    // Another control took the mouse before the row received the press.
                    let field = list.get_item(2).unwrap().1.area();
                    let press = Event::MouseDown(MouseDownEvent { abs: field.clipped_rect(&cx).center(),
                        button, window_id, time, modifiers: Default::default(), handled: Default::default() });
                    assert!(matches!(press.hits(&mut cx, field), Hit::FingerDown(_)));
                }
                let down = cx.capture_actions(|cx| rows.root.handle_event(cx, &Event::MouseDown(MouseDownEvent {
                    abs, button, window_id, time, modifiers: Default::default(), handled: Default::default(),
                }), &mut Scope::empty()));
                let time = time + 0.05;
                let up = cx.capture_actions(|cx| rows.root.handle_event(cx, &Event::MouseUp(MouseUpEvent {
                    abs, button, window_id, time, modifiers: Default::default(),
                }), &mut Scope::empty()));
                cx.dispatch_studio_msg(StudioToApp::MouseUp(RemoteMouseUp {
                    x: abs.x, y: abs.y, time, button_raw_bits: button.bits(), ..Default::default()
                }), window_id, DVec2::default());
                let emitted: Vec<_> = list.item_actions(&down).collect();
                if button.is_secondary() && row != 2 && !outside {
                    assert!(matches!(&emitted[..], [PortalListAction::ItemContextMenu { item_id, abs: at }]
                        if *item_id == row && *at == abs), "expected one context menu for button row {row}, got {emitted:?}");
                } else {
                    assert!(emitted.is_empty(), "the control owns this press");
                }
                assert!(list.item_actions(&up).next().is_none(), "release must not activate the list item");
                if button.is_primary() {
                    assert!(item.button(&cx, ids!(open)).clicked(&up), "the primary click activates the row button");
                }
            }
        });
    }

    fn finger(state: TouchState, at: DVec2, time: f64) -> Event {
        Event::TouchUpdate(crate::event::TouchUpdateEvent {
            time,
            window_id: WindowId(1, 1),
            modifiers: KeyModifiers::default(),
            touches: vec![crate::event::TouchPoint {
                state,
                abs: at,
                time,
                uid: 1,
                rotation_angle: 0.0,
                force: 1.0,
                radius: dvec2(1.0, 1.0),
                handled: Cell::new(Area::Empty),
                sweep_lock: Cell::new(Area::Empty),
            }],
        })
    }

    /// A finger on a row that then scrolls the list: the list takes the
    /// finger and the row lets go AT ONCE, through the list's own dispatch —
    /// not pressed any more before the finger lifts, no capture of it left,
    /// and the lift clicks nothing. The same press lifted in place clicks.
    #[test]
    fn a_row_the_list_scrolls_from_under_the_finger_lets_go_at_once() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let rows = ButtonRows::new(&mut cx);
        let at = dvec2(100.0, ButtonRows::ROW * 1.5);
        // A tap on row 1 clicks it.
        assert!(!rows.send(&mut cx, &finger(TouchState::Start, at, 0.0)));
        assert!(rows.pressed(&cx, 1), "the row did not take the finger");
        assert!(rows.send(&mut cx, &finger(TouchState::Stop, at, 0.05)), "a tap on the row no longer clicks");
        assert!(!rows.pressed(&cx, 1));
        // The same press, then the finger scrolls the list.
        rows.send(&mut cx, &finger(TouchState::Start, at, 1.0));
        assert!(rows.pressed(&cx, 1));
        let mut clicked = false;
        for step in 1..=4 {
            clicked |= rows.send(&mut cx, &finger(TouchState::Move, at + dvec2(0.0, -8.0 * step as f64), 1.0 + 0.016 * step as f64));
        }
        assert!(!rows.pressed(&cx, 1), "the row still looks pressed while the list scrolls");
        clicked |= rows.send(&mut cx, &finger(TouchState::Stop, at + dvec2(0.0, -32.0), 1.1));
        assert!(!clicked, "the row the finger scrolled clicked");
        assert!(!cx.fingers.any_areas_captured(), "the lift left a capture behind");
        });
    }

    fn two_fingers(a: (TouchState, DVec2), b: (TouchState, DVec2), time: f64) -> Event {
        let point = |uid: u64, (state, abs): (TouchState, DVec2)| crate::event::TouchPoint {
            state,
            abs,
            time,
            uid,
            rotation_angle: 0.0,
            force: 1.0,
            radius: dvec2(1.0, 1.0),
            handled: Cell::new(Area::Empty),
            sweep_lock: Cell::new(Area::Empty),
        };
        Event::TouchUpdate(crate::event::TouchUpdateEvent {
            time,
            window_id: WindowId(1, 1),
            modifiers: KeyModifiers::default(),
            touches: vec![point(1, a), point(2, b)],
        })
    }

    /// C: a control that handled the claiming move BEFORE the list (drawn
    /// over it, dispatched first) is not the list's child, so the list's own
    /// cancel walk never reaches it. The claim queues a cancellation the loop
    /// delivers right after that event: the control lets go before any
    /// further input, and nothing clicks.
    #[test]
    fn a_control_handled_before_the_claim_lets_go_before_the_next_input() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let mut rows = ButtonRows::new(&mut cx);
        let mut control = cx.with_vm(crate::button::Button::script_new_with_default);
        let mut control_list = DrawList2d::new(&mut cx);
        rows.draw(&mut cx);
        frame_over(&mut cx, &mut control, &rows.pass, &mut control_list);
        let at = dvec2(100.0, ButtonRows::ROW * 1.5);
        let control = std::cell::RefCell::new(control);
        let mut first = |cx: &mut Cx, event: &Event| {
            let actions = cx.capture_actions(|cx| control.borrow_mut().handle_event(cx, event, &mut Scope::empty()));
            actions.iter().any(|a| {
                matches!(
                    a.as_widget_action().map(|w| w.cast::<crate::button::ButtonAction>()),
                    Some(crate::button::ButtonAction::Clicked(_))
                )
            })
        };
        let pressed = |cx: &Cx| control.borrow().animator_in_state(cx, ids!(hover.down));
        let mut clicked = rows.send_with(&mut cx, &finger(TouchState::Start, at, 0.0), &mut first);
        assert!(pressed(&cx), "the control did not take the finger");
        // ONE move, past the list's threshold: the control handles it first,
        // then the list takes the finger. No further input follows before
        // the check.
        clicked |= rows.send_with(&mut cx, &finger(TouchState::Move, at + dvec2(0.0, -8.0), 0.016), &mut first);
        assert!(!pressed(&cx), "the control still looks pressed after the list took the finger");
        clicked |= rows.send_with(&mut cx, &finger(TouchState::Stop, at + dvec2(0.0, -32.0), 0.1), &mut first);
        assert!(!clicked, "the control clicked");
        assert!(!cx.fingers.any_areas_captured());
        });
    }

    /// D: a finger whose press was taken away counts as no capture and hides
    /// no other finger: still down, in one batch with a second finger's press
    /// on the very same row, the second press is an ordinary press.
    #[test]
    fn a_cancelled_finger_blocks_no_other_finger_in_the_same_batch() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let rows = ButtonRows::new(&mut cx);
        let at = dvec2(100.0, ButtonRows::ROW * 1.5);
        rows.send(&mut cx, &finger(TouchState::Start, at, 0.0));
        assert!(rows.pressed(&cx, 1));
        let row_area = {
            let list = rows.list(&cx);
            let list = list.borrow().unwrap();
            list.items.get(&1).unwrap().widget.area()
        };
        // The host takes finger 1 away; it stays down.
        let one: crate::event::DigitId = live_id_num!(touch, 1).into();
        cx.fingers.cancel_digit(one);
        rows.send(&mut cx, &Event::FingerCancel(FingerCancelEvent {
            window_id: WindowId(1, 1),
            digit_id: one,
            device: crate::event::DigitDevice::Touch { uid: 1 },
            abs: at,
            time: 0.05,
            modifiers: KeyModifiers::default(),
        }));
        assert!(!rows.pressed(&cx, 1));
        assert!(!cx.fingers.is_area_captured(row_area), "the cancelled capture still counts as a live one");
        // Finger 1 moves a little while finger 2 lands on the same row.
        rows.send(&mut cx, &two_fingers((TouchState::Move, at + dvec2(1.0, 0.0)), (TouchState::Start, at + dvec2(10.0, 0.0)), 0.1));
        assert!(rows.pressed(&cx, 1), "finger 2's press was hidden by finger 1's cancelled capture");
        assert!(cx.fingers.is_area_captured(row_area), "finger 2's press is not a live capture");
        });
    }

    pub(super) fn finger_of(uid: u64, state: TouchState, at: DVec2, time: f64) -> Event {
        Event::TouchUpdate(crate::event::TouchUpdateEvent {
            time,
            window_id: WindowId(1, 1),
            modifiers: KeyModifiers::default(),
            touches: vec![crate::event::TouchPoint {
                state,
                abs: at,
                time,
                uid,
                rotation_angle: 0.0,
                force: 1.0,
                radius: dvec2(1.0, 1.0),
                handled: Cell::new(Area::Empty),
                sweep_lock: Cell::new(Area::Empty),
            }],
        })
    }

    /// A cancelled finger stays that row's cancelled finger through a redraw
    /// (its record follows the row's new area), and a touch's moves and lift
    /// resolve by its own finger: finger A — cancelled, still down — moving
    /// and lifting after the redraw never releases finger B's press of the
    /// same row. Only B's own lift clicks.
    #[test]
    fn a_cancelled_finger_never_releases_another_fingers_press_after_a_redraw() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let mut rows = ButtonRows::new(&mut cx);
        let at = dvec2(100.0, ButtonRows::ROW * 1.5);
        let mut clicked = rows.send(&mut cx, &finger_of(1, TouchState::Start, at, 0.0));
        let one: crate::event::DigitId = live_id_num!(touch, 1).into();
        cx.fingers.cancel_digit(one);
        clicked |= rows.send(&mut cx, &Event::FingerCancel(FingerCancelEvent {
            window_id: WindowId(1, 1),
            digit_id: one,
            device: crate::event::DigitDevice::Touch { uid: 1 },
            abs: at,
            time: 0.05,
            modifiers: KeyModifiers::default(),
        }));
        assert!(!rows.pressed(&cx, 1));
        // The row is redrawn: its area changes.
        let before = rows.list(&cx).borrow().unwrap().items.get(&1).unwrap().widget.area();
        rows.draw(&mut cx);
        let after = rows.list(&cx).borrow().unwrap().items.get(&1).unwrap().widget.area();
        assert_ne!(before, after, "the redraw did not move the row's area; the test proves nothing");
        // Finger B presses the same row.
        clicked |= rows.send(&mut cx, &finger_of(2, TouchState::Start, at + dvec2(10.0, 0.0), 0.1));
        assert!(rows.pressed(&cx, 1), "finger B did not press the row");
        // Finger A moves a little and lifts, over the row, while B holds it.
        clicked |= rows.send(&mut cx, &finger_of(1, TouchState::Move, at + dvec2(1.0, 0.0), 0.15));
        clicked |= rows.send(&mut cx, &finger_of(1, TouchState::Stop, at + dvec2(1.0, 0.0), 0.2));
        assert!(!clicked, "finger A's lift released finger B's press");
        assert!(rows.pressed(&cx, 1), "finger A's lift ended finger B's press");
        // B's own lift clicks.
        assert!(rows.send(&mut cx, &finger_of(2, TouchState::Stop, at + dvec2(10.0, 0.0), 0.25)), "finger B's tap did not click");
        assert!(!cx.fingers.any_areas_captured());
        });
    }

    /// E: a pressed row that scrolls out of view (a wheel under a resting
    /// finger — no claim) is recycled only after its press is cancelled; the
    /// cancel reaches it in the recycled pool, and the lift clicks nothing.
    #[test]
    fn a_pressed_row_recycled_out_of_view_lets_go_and_never_clicks() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let mut rows = ButtonRows::new(&mut cx);
        rows.list(&cx).borrow_mut().unwrap().reuse_items = true;
        rows.draw(&mut cx);
        let at = dvec2(100.0, ButtonRows::ROW * 0.5);
        rows.send(&mut cx, &finger(TouchState::Start, at, 0.0));
        assert!(rows.any_pressed(&cx));
        let pressed_row = {
            let list = rows.list(&cx);
            let list = list.borrow().unwrap();
            list.items.get(&0).expect("row 0 not drawn").widget.clone()
        };
        // The wheel takes the list far down; the rows are redrawn and row 0 leaves.
        let wheel = Event::Scroll(ScrollEvent {
            window_id: WindowId(1, 1),
            scroll: dvec2(0.0, 600.0),
            abs: dvec2(100.0, 60.0),
            modifiers: KeyModifiers::default(),
            handled_x: Cell::new(false),
            handled_y: Cell::new(false),
            is_mouse: true,
            time: 0.1,
            phase: ScrollPhase::None,
        });
        rows.send(&mut cx, &wheel);
        rows.draw(&mut cx);
        {
            let list = rows.list(&cx);
            let list = list.borrow().unwrap();
            assert!(!list.items.contains_key(&0), "row 0 is still in view; the test proves nothing");
        }
        // The loop delivers what the draw queued.
        rows.clock.set(rows.clock.get() + 1.0);
        for cancel in cx.fingers.take_pending_cancels(rows.clock.get()) {
            rows.send(&mut cx, &Event::FingerCancel(cancel));
        }
        let still_pressed = pressed_row
            .borrow::<crate::button::Button>()
            .is_some_and(|b| b.animator_in_state(&cx, ids!(hover.down)));
        assert!(!still_pressed, "the recycled row still looks pressed");
        let clicked = rows.send(&mut cx, &finger(TouchState::Stop, at, 0.3));
        assert!(!clicked, "the recycled row clicked on the lift");
        assert!(!rows.any_pressed(&cx));
        });
    }

    /// The host takes the finger away (the phone rotated): one FingerCancel
    /// through the list ends the row's press there, and nothing clicks.
    #[test]
    fn a_host_cancel_through_the_list_ends_the_rows_press() {
        crate::on_test_cx(|| {
        let mut cx = test_cx();
        let rows = ButtonRows::new(&mut cx);
        let at = dvec2(100.0, ButtonRows::ROW * 1.5);
        rows.send(&mut cx, &finger(TouchState::Start, at, 0.0));
        assert!(rows.pressed(&cx, 1));
        let digit: crate::event::DigitId = live_id_num!(touch, 1).into();
        cx.fingers.cancel_digit(digit);
        let mut clicked = rows.send(&mut cx, &Event::FingerCancel(FingerCancelEvent {
            window_id: WindowId(1, 1),
            digit_id: digit,
            device: crate::event::DigitDevice::Touch { uid: 1 },
            abs: at,
            time: 0.02,
            modifiers: KeyModifiers::default(),
        }));
        assert!(!rows.pressed(&cx, 1), "the row still looks pressed after the cancel");
        clicked |= rows.send(&mut cx, &finger(TouchState::Stop, at, 0.03));
        assert!(!clicked, "a cancelled press clicked");
        assert!(!cx.fingers.any_areas_captured());
        });
    }

    /// A selectable list of three kinds of row: a bare label, a row of two
    /// labels, a column of two. A mouse drag from the first row into the
    /// third selects across all of them (and never scrolls), and a copy
    /// gives their text, rows on their own lines, a row's labels joined by a
    /// space and a column's by a newline. Cmd+A then takes every row.
    #[test]
    fn a_mouse_drag_selects_across_rows_of_labels_and_copies_their_text() {
        let mut cx = test_cx();
        let cx: &mut Cx = &mut cx;
        let root = cx.with_vm(|vm| {
            let value = crate::script_eval!(vm, {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{
                    width: Fill height: Fill flow: Down
                    list := PortalList{
                        width: Fill height: Fill flow: Down
                        selectable: true
                        Plain := Label{width: Fill text: "first row"}
                        Pair := View{width: Fill height: Fit flow: Right
                            a := Label{text: "left"}
                            b := Label{text: "right"}
                        }
                        Column := View{width: Fill height: Fit flow: Down
                            a := Label{text: "top"}
                            b := Label{text: "bottom"}
                        }
                    }
                }
            });
            WidgetRef::script_from_value(vm, value)
        });
        let pass = DrawPass::new(cx);
        let mut draw_list = DrawList2d::new(cx);
        let mut draw = |cx: &mut Cx| {
            pass.set_size(cx, PANE);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&pass, None);
            draw_list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(PANE, Layout::flow_down());
            let mut scope = Scope::empty();
            while let Some(step) = root.draw_walk(&mut cx2d, &mut scope, Walk::fill()).step() {
                if let Some(mut list) = step.borrow_mut::<PortalList>() {
                    list.set_item_range(&mut cx2d, 0, 3);
                    while let Some(row) = list.next_visible_item(&mut cx2d) {
                        let Some(&template) = [id!(Plain), id!(Pair), id!(Column)].get(row) else { continue };
                        let item = list.item(&mut cx2d, row, template);
                        item.draw_all(&mut cx2d, &mut Scope::empty());
                    }
                }
            }
            cx2d.end_pass_sized_turtle();
            draw_list.end(&mut cx2d);
            cx2d.end_pass(&pass);
        };
        for _ in 0..3 {
            draw(cx);
        }
        let list = root.portal_list(cx, ids!(list));
        let row_rect = |cx: &Cx, row: usize| list.borrow().unwrap().items.get(&row).expect("row drawn").widget.area().rect(cx);
        let first = row_rect(cx, 0);
        let last = row_rect(cx, 2);
        assert!(first.size.y > 0.0 && last.size.y > 0.0, "rows not laid out");
        let start = first.pos + dvec2(1.0, first.size.y * 0.5);
        let end = last.pos + last.size - dvec2(1.0, 1.0);
        let win = WindowId(1, 1);
        let send = |cx: &mut Cx, e: Event| {
            root.handle_event(cx, &e, &mut Scope::empty());
        };
        // The platform marks the button held for the drag, as its loop does.
        cx.fingers.first_mouse_button = Some((MouseButton::PRIMARY, win));
        send(cx, Event::MouseDown(MouseDownEvent { abs: start, button: MouseButton::PRIMARY, window_id: win, modifiers: KeyModifiers::default(), handled: Cell::new(Area::Empty), time: 1.0 }));
        for k in 1..=8 {
            let at = start + (end - start) * (k as f64 / 8.0);
            send(cx, Event::MouseMove(MouseMoveEvent { abs: at, lock_delta: Vec2d::default(), window_id: win, modifiers: KeyModifiers::default(), time: 1.0 + k as f64 * 0.02, handled: Cell::new(Area::Empty) }));
        }
        cx.fingers.first_mouse_button = None;
        send(cx, Event::MouseUp(MouseUpEvent { abs: end, button: MouseButton::PRIMARY, window_id: win, modifiers: KeyModifiers::default(), time: 1.3 }));
        draw(cx);
        assert!(list.has_selection(), "the drag selected nothing");
        // What Cmd+C puts on the clipboard (the TextCopy answer).
        assert_eq!(list.borrow().unwrap().get_selected_text(), "first row\nleft right\ntop\nbottom");
        assert_eq!(row_rect(cx, 0).pos, first.pos, "a mouse drag must not scroll a selectable list");
        // Cmd+A: every row; rows the list never drew come from the owner.
        list.borrow_mut().unwrap().select_all(cx);
        assert_eq!(list.borrow().unwrap().get_selected_text(), "first row\nleft right\ntop\nbottom");
    }

    struct SpliceRows {
        root: WidgetRef,
        pass: DrawPass,
        draw_list: DrawList2d,
        rows: Vec<String>,
    }

    impl SpliceRows {
        fn new(cx: &mut Cx, rows: &[&str]) -> Self {
            let root = cx.with_vm(|vm| {
                let value = crate::script_eval!(vm, {
                    use mod.prelude.widgets.*
                    use mod.widgets.*
                    View{
                        width: Fill height: Fill flow: Down
                        list := PortalList{
                            width: Fill height: Fill flow: Down
                            selectable: true
                            emit_item_actions: true
                            Row := Label{width: Fill text: ""}
                        }
                    }
                });
                WidgetRef::script_from_value(vm, value)
            });
            let mut fixture = Self {
                root,
                pass: DrawPass::new(cx),
                draw_list: DrawList2d::new(cx),
                rows: rows.iter().map(|&text| text.to_owned()).collect(),
            };
            for _ in 0..3 {
                fixture.draw(cx);
            }
            fixture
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
            while let Some(step) = self.root.draw_walk(&mut cx2d, &mut scope, Walk::fill()).step() {
                let Some(mut list) = step.borrow_mut::<PortalList>() else { continue };
                list.set_item_range(&mut cx2d, 0, self.rows.len());
                while let Some(id) = list.next_visible_item(&mut cx2d) {
                    if let Some(text) = self.rows.get(id) {
                        let item = list.item(&mut cx2d, id, id!(Row));
                        item.set_text(&mut cx2d, text);
                        item.draw_all(&mut cx2d, &mut scope);
                    }
                }
            }
            cx2d.end_pass_sized_turtle();
            self.draw_list.end(&mut cx2d);
            cx2d.end_pass(&self.pass);
        }

        fn splice(&mut self, cx: &mut Cx, at: usize, removed: usize) {
            self.rows.drain(at..at + removed);
            self.list(cx).splice_items(cx, at, removed, 0);
        }

        fn send(&self, cx: &mut Cx, event: &Event) -> ActionsBuf {
            let actions = cx.capture_actions(|cx| self.root.handle_event(cx, event, &mut Scope::empty()));
            if let Event::TouchUpdate(e) = event {
                cx.fingers.process_touch_update_end(&e.touches);
            }
            actions
        }

        fn list(&self, cx: &Cx) -> PortalListRef {
            self.root.portal_list(cx, ids!(list))
        }

        fn row_rect(&self, cx: &Cx, id: usize) -> Rect {
            self.list(cx).borrow().unwrap().items.get(&id).expect("row drawn").widget.area().rect(cx)
        }

        fn row_selection(&self, cx: &Cx, id: usize) -> (u32, u32) {
            let list = self.list(cx);
            let item = list.borrow().unwrap().items.get(&id).expect("row drawn").widget.clone();
            let mut node = a11y_tree::Node::default();
            item.borrow::<crate::label::Label>().unwrap().semantics(cx, &mut node);
            node.text.unwrap().selection
        }

        fn select_between(&self, cx: &mut Cx, start_row: usize, end_row: usize, time: f64, release: bool) {
            let endpoint = |row, offset| {
                let label = self.list(cx).get_item(row).expect("row drawn").1;
                let rect = label.area().rect(cx);
                (0..(rect.size.x * 2.0) as usize)
                    .map(|x| dvec2(rect.pos.x + x as f64 * 0.5, rect.center().y))
                    .find(|&point| label.selection_point_to_char_index(cx, point) == Some(offset))
                    .expect("the endpoint must hit the intended label and byte offset")
            };
            let start = endpoint(start_row, 0);
            let end = endpoint(end_row, self.rows[end_row].len());
            let window_id = WindowId(1, 1);
            let button = MouseButton::PRIMARY;
            cx.fingers.first_mouse_button = Some((button, window_id));
            self.send(cx, &Event::MouseDown(MouseDownEvent {
                abs: start, button, window_id, time, modifiers: Default::default(), handled: Cell::new(Area::Empty),
            }));
            self.send(cx, &Event::MouseMove(MouseMoveEvent {
                abs: end, lock_delta: Default::default(), window_id, time: time + 0.1,
                modifiers: Default::default(), handled: Cell::new(Area::Empty),
            }));
            if release {
                cx.fingers.first_mouse_button = None;
                self.send(cx, &Event::MouseUp(MouseUpEvent {
                    abs: end, button, window_id, time: time + 0.2, modifiers: Default::default(),
                }));
            }
        }
    }

    #[test]
    fn splice_items_remaps_or_clears_pending_item_press() {
        crate::on_test_cx(|| {
            let mut cx = test_cx();
            let long_press = |uid, abs, time| Event::LongPress(crate::event::LongPressEvent {
                window_id: WindowId(1, 1), abs, uid, time,
            });
            let mut rows = SpliceRows::new(&mut cx, &["row 0", "row 1", "row 2"]);
            let list = rows.list(&cx);
            let at = rows.row_rect(&cx, 1).center();
            rows.send(&mut cx, &finger_of(1, TouchState::Start, at, 1.0));
            rows.splice(&mut cx, 0, 1);
            let actions = rows.send(&mut cx, &long_press(1, at, 1.6));
            assert!(matches!(list.item_actions(&actions).collect::<Vec<_>>().as_slice(),
                [PortalListAction::ItemContextMenu { item_id: 0, .. }]));
            rows.send(&mut cx, &finger_of(1, TouchState::Stop, at, 1.7));

            let mut rows = SpliceRows::new(&mut cx, &["row 0", "row 1", "row 2"]);
            let list = rows.list(&cx);
            let at = rows.row_rect(&cx, 1).center();
            rows.send(&mut cx, &finger_of(2, TouchState::Start, at, 2.0));
            rows.splice(&mut cx, 0, 1);
            let actions = rows.send(&mut cx, &finger_of(2, TouchState::Stop, at, 2.1));
            assert!(matches!(list.item_actions(&actions).collect::<Vec<_>>().as_slice(),
                [PortalListAction::ItemClicked { item_id: Some(0), .. }]));

            // Redraw so the replacement row is under the finger. Test a tap
            // with its own press: a long press already suppresses a later click.
            for uid in [3, 4] {
                let time = uid as f64;
                let mut rows = SpliceRows::new(&mut cx, &["row 0", "row 1", "row 2"]);
                let list = rows.list(&cx);
                let at = rows.row_rect(&cx, 1).center();
                rows.send(&mut cx, &finger_of(uid, TouchState::Start, at, time));
                assert!(matches!(list.borrow().unwrap().item_press, Some((_, Some(1), _))));
                rows.splice(&mut cx, 1, 1);
                rows.draw(&mut cx);
                assert_eq!(list.borrow().unwrap().item_at(&cx, at), Some(1));
                if uid == 3 {
                    let actions = rows.send(&mut cx, &long_press(uid, at, time + 0.6));
                    assert!(list.item_actions(&actions).next().is_none());
                    rows.send(&mut cx, &finger_of(uid, TouchState::Stop, at, time + 0.7));
                } else {
                    let actions = rows.send(&mut cx, &finger_of(uid, TouchState::Stop, at, time + 0.1));
                    assert!(list.item_actions(&actions).next().is_none());
                }
            }
        });
    }

    #[test]
    fn splice_items_shifts_or_clears_selection() {
        crate::on_test_cx(|| {
            {
                let mut cx = test_cx();
                let mut rows = SpliceRows::new(&mut cx, &["zero", "one", "two", "three"]);
                let list = rows.list(&cx);
                rows.select_between(&mut cx, 2, 2, 1.0, true);
                assert_eq!(list.selected_entries(), Some((2, 2)));
                assert_eq!(list.borrow().unwrap().get_selected_text(), "two");
                assert_eq!(rows.row_selection(&cx, 2), (0, 3));
                rows.splice(&mut cx, 1, 1);
                assert_eq!(list.selected_entries(), Some((1, 1)));
                assert!(list.has_selection());
                assert_eq!(list.borrow().unwrap().get_selected_text(), "two");
                assert_eq!(rows.row_selection(&cx, 1), (0, 3));
                assert_eq!(rows.row_selection(&cx, 0), (0, 0));
                assert_eq!(rows.row_selection(&cx, 2), (0, 0));
            }
            {
                let mut cx = test_cx();
                let mut rows = SpliceRows::new(&mut cx, &["zero", "one", "two", "three"]);
                let list = rows.list(&cx);
                rows.select_between(&mut cx, 1, 1, 2.0, false);
                let mut inner = list.borrow_mut().unwrap();
                inner.select_unit = inner.get_selection_range();
                assert!(inner.is_selecting && inner.has_selection());
                drop(inner);
                rows.splice(&mut cx, 1, 1);
                cx.fingers.first_mouse_button = None;
                let inner = list.borrow().unwrap();
                assert!(inner.get_selection_range().is_none() && !inner.has_selection());
                assert!(!inner.is_selecting && inner.select_scroll_state.is_none() && inner.select_unit.is_none());
                assert_eq!(rows.row_selection(&cx, 0), (0, 0));
                assert_eq!(rows.row_selection(&cx, 1), (0, 0));
            }
            for start_row in [2, 1] {
                let mut cx = test_cx();
                let mut rows = SpliceRows::new(&mut cx, &["zero", "one", "two"]);
                let list = rows.list(&cx);
                rows.select_between(&mut cx, start_row, 2, 3.0, true);
                assert_eq!(list.selected_entries(), Some((start_row, 2)));
                rows.splice(&mut cx, 2, 1);
                if start_row == 2 {
                    assert!(list.borrow().unwrap().get_selection_range().is_none() && !list.has_selection());
                    assert_eq!(list.selected_entries(), None);
                    assert_eq!(rows.row_selection(&cx, 1), (0, 0));
                } else {
                    assert_eq!(list.selected_entries(), Some((1, 1)));
                    assert_eq!(list.borrow().unwrap().get_selected_text(), "one");
                    assert_eq!(rows.row_selection(&cx, 1), (0, 3));
                    assert_eq!(rows.row_selection(&cx, 0), (0, 0));
                }
            }
        });
    }

    #[test]
    fn scrollbar_drag_continues_past_recycled_rows_and_horizontal_exit() {
        crate::on_test_cx(|| {
            let mut cx = test_cx();
            let labels: Vec<String> = (0..40).map(|i| format!("Part row {i}")).collect();
            let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
            let mut rows = SpliceRows::new(&mut cx, &refs);
            let list = rows.list(&cx);

            let bar_rect = list.borrow().unwrap().scroll_bar.area().clipped_rect(&cx);
            assert!(bar_rect.size.x > 0.0 && bar_rect.size.y > 40.0, "scrollbar track drawn: {bar_rect:?}");

            let window_id = WindowId(1, 1);
            let button = MouseButton::PRIMARY;
            // Press near the top of the scrollbar thumb (overlapping row 0).
            let down_pos = dvec2(bar_rect.center().x, bar_rect.pos.y + 8.0);
            cx.fingers.first_mouse_button = Some((button, window_id));
            rows.send(&mut cx, &Event::MouseDown(MouseDownEvent {
                abs: down_pos,
                button,
                window_id,
                time: 1.0,
                modifiers: Default::default(),
                handled: Cell::new(Area::Empty),
            }));
            assert!(list.borrow().unwrap().scroll_bar.is_dragging(), "scrollbar drag engaged on press");
            assert!(list.borrow().unwrap().scroll_bar.is_area_captured(&cx), "scrollbar captured pointer");

            // Drag downward in steps while moving far horizontally outside the narrow scrollbar track.
            let mut prev_pos = list.borrow().unwrap().scroll_bar.get_scroll_pos();
            for (step, (x_off, y_frac)) in [(-40.0, 0.25), (-120.0, 0.55), (-180.0, 0.85)].into_iter().enumerate() {
                let t = 1.1 + step as f64 * 0.1;
                let move_pos = dvec2(bar_rect.center().x + x_off, bar_rect.pos.y + bar_rect.size.y * y_frac);
                rows.send(&mut cx, &Event::MouseMove(MouseMoveEvent {
                    abs: move_pos,
                    lock_delta: Default::default(),
                    window_id,
                    time: t,
                    modifiers: Default::default(),
                    handled: Cell::new(Area::Empty),
                }));
                rows.draw(&mut cx);
                // Flush any queued FingerCancel events just like the platform event loop does.
                let cancels = cx.fingers.take_pending_cancels(t + 0.01);
                assert!(cancels.is_empty(), "scrollbar drag must not trigger row-recycle FingerCancel: {cancels:?}");
                for cancel in cancels {
                    rows.send(&mut cx, &Event::FingerCancel(cancel));
                }
                let inner = list.borrow().unwrap();
                let pos = inner.scroll_bar.get_scroll_pos();
                assert!(inner.scroll_bar.is_dragging(), "scrollbar stays dragging after step {step}");
                assert!(inner.scroll_bar.is_area_captured(&cx), "scrollbar keeps capture after step {step}");
                assert!(pos > prev_pos + 1.0, "scrollbar scrolled further at step {step}: {prev_pos} -> {pos}");
                prev_pos = pos;
            }
            assert!(list.first_id() > 5, "initial rows scrolled well past top without aborting drag");

            // Drag back upward while still horizontally outside the track.
            let up_move = dvec2(bar_rect.center().x - 160.0, bar_rect.pos.y + 8.0);
            rows.send(&mut cx, &Event::MouseMove(MouseMoveEvent {
                abs: up_move,
                lock_delta: Default::default(),
                window_id,
                time: 1.5,
                modifiers: Default::default(),
                handled: Cell::new(Area::Empty),
            }));
            rows.draw(&mut cx);
            assert!(list.borrow().unwrap().scroll_bar.get_scroll_pos() < prev_pos, "scrollbar drags back up while outside track");

            // Releasing ends the drag cleanly.
            cx.fingers.first_mouse_button = None;
            rows.send(&mut cx, &Event::MouseUp(MouseUpEvent {
                abs: up_move,
                button,
                window_id,
                time: 1.6,
                modifiers: Default::default(),
            }));
            assert!(!list.borrow().unwrap().scroll_bar.is_dragging(), "release ends scrollbar drag");
        });
    }

