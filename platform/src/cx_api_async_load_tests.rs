    use super::*;

    #[test]
    fn pending_async_loads_sum_registered_probes_by_kind() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        assert!(cx.pending_async_loads().is_empty());
        cx.register_async_load_probe("image", |_| 2);
        cx.register_async_load_probe("glyph", |_| 0);
        assert_eq!(cx.pending_async_loads(), vec![("image", 2)]);
        // registering a kind again replaces its probe
        cx.register_async_load_probe("image", |_| 0);
        cx.register_async_load_probe("glyph", |_| 5);
        assert_eq!(cx.pending_async_loads(), vec![("glyph", 5)]);
    }

    #[test]
    fn frame_requests_count_next_frames_and_redraws_outside_a_draw() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let start = cx.frame_requests();
        cx.new_next_frame();
        cx.redraw_all();
        assert_eq!(cx.frame_requests(), start + 2);
        // a redraw asked inside a draw is spent by that draw: no request
        let list = crate::draw_list::DrawList::new(&mut cx);
        cx.in_draw_event = true;
        cx.redraw_list(list.id());
        cx.in_draw_event = false;
        assert_eq!(cx.frame_requests(), start + 2);
    }
