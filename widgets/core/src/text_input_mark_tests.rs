    use super::{mark_band_rect, TextMark, TextMarkKind, TextMarkSet};
    use crate::makepad_draw::*;

    // --- a range onto the runs that have to draw it -----------------------

    #[test]
    fn a_mark_clips_into_the_run_that_holds_it() {
        // "hello world", laid out as two runs: "hello " at 0 and "world" at 6.
        let mark = TextMark::error(6, 11);
        assert_eq!(mark.clip_to(0, 6), None);
        assert_eq!(mark.clip_to(6, 5), Some(0..5));
    }

    #[test]
    fn a_mark_spanning_two_runs_clips_into_both() {
        let mark = TextMark::warning(3, 9);
        assert_eq!(mark.clip_to(0, 6), Some(3..6));
        assert_eq!(mark.clip_to(6, 5), Some(0..3));
    }

    #[test]
    fn a_mark_past_the_end_is_clamped_to_the_text() {
        let mark = TextMark::error(2, 900);
        assert_eq!(mark.clip_to(0, 11), Some(2..11));
    }

    #[test]
    fn a_mark_that_misses_a_run_yields_nothing() {
        assert_eq!(TextMark::error(0, 4).clip_to(6, 5), None);
        assert_eq!(TextMark::error(20, 24).clip_to(6, 5), None);
    }

    #[test]
    fn an_empty_mark_yields_nothing() {
        let mark = TextMark::note(4, 4);
        assert!(mark.is_empty());
        assert_eq!(mark.clip_to(0, 11), None);
    }

    #[test]
    fn a_mark_given_back_to_front_is_normalised() {
        let mark = TextMark::new(9, 3, TextMarkKind::Error);
        assert_eq!((mark.start, mark.end), (3, 9));
        assert_eq!(mark.clip_to(0, 11), Some(3..9));
    }

    // --- one mark, one band per row it touches ---------------------------

    #[test]
    fn a_band_hangs_from_the_rows_baseline() {
        // A row 16 lpxs tall with a 12 lpx ascender, drawn at 2x.
        let band = mark_band_rect(dvec2(100.0, 50.0), dvec2(4.0, 0.0), 30.0, 12.0, 2.0, 5.0);
        assert_eq!(band.pos.x, 100.0 + 8.0);
        assert_eq!(band.pos.y, 50.0 + 24.0);
        assert_eq!(band.size.x, 60.0);
        assert_eq!(band.size.y, 5.0);
    }

    #[test]
    fn a_mark_split_across_a_wrap_gets_a_band_per_row() {
        // What the layout hands back for a mark that wraps: the tail of row 0
        // from x=40, then the head of row 1 from x=0. Row 1 sits 20 lpxs lower.
        let rows = [
            (dvec2(40.0, 0.0), 60.0, 12.0),
            (dvec2(0.0, 20.0), 25.0, 12.0),
        ];
        let bands: Vec<Rect> = rows
            .iter()
            .map(|(origin, width, ascender)| {
                mark_band_rect(dvec2(10.0, 10.0), *origin, *width, *ascender, 1.0, 4.0)
            })
            .collect();

        assert_eq!(bands.len(), 2);
        // Each piece hangs from its own row's baseline, not from the first's.
        assert_eq!(bands[0].pos.y, 10.0 + 12.0);
        assert_eq!(bands[1].pos.y, 10.0 + 32.0);
        // The second piece starts at the left edge of the text, not where the
        // first one ended.
        assert_eq!(bands[0].pos.x, 50.0);
        assert_eq!(bands[1].pos.x, 10.0);
        // And both bands are the same height: the wave is in pixels.
        assert_eq!(bands[0].size.y, bands[1].size.y);
    }

    #[test]
    fn a_band_is_the_same_height_under_a_heading_as_under_a_caption() {
        let caption = mark_band_rect(DVec2::default(), dvec2(0.0, 0.0), 40.0, 9.0, 1.0, 4.0);
        let heading = mark_band_rect(DVec2::default(), dvec2(0.0, 0.0), 40.0, 30.0, 1.0, 4.0);
        assert_eq!(caption.size.y, heading.size.y);
        // ...and each still sits on its own baseline.
        assert_eq!(caption.pos.y, 9.0);
        assert_eq!(heading.pos.y, 30.0);
    }

    #[test]
    fn a_zero_width_piece_makes_a_zero_width_band() {
        let band = mark_band_rect(DVec2::default(), dvec2(5.0, 0.0), -3.0, 10.0, 1.0, 4.0);
        assert_eq!(band.size.x, 0.0);
    }

    // --- the set ----------------------------------------------------------

    #[test]
    fn marks_are_dropped_on_edit() {
        let mut marks = TextMarkSet::default();
        marks.set([TextMark::error(0, 4), TextMark::warning(6, 9)]);
        assert_eq!(marks.len(), 2);

        assert!(marks.clear_on_edit());
        assert!(marks.is_empty());
        // Nothing to drop the second time, so nothing to redraw for either.
        assert!(!marks.clear_on_edit());
    }

    #[test]
    fn overlapping_marks_both_survive() {
        let mut marks = TextMarkSet::default();
        marks.set([TextMark::warning(0, 20), TextMark::error(4, 9)]);
        assert_eq!(marks.len(), 2);
        assert_eq!(marks.as_slice()[0].kind, TextMarkKind::Warning);
        assert_eq!(marks.as_slice()[1].kind, TextMarkKind::Error);
    }

    #[test]
    fn empty_marks_never_reach_the_draw_walk() {
        let mut marks = TextMarkSet::default();
        marks.set([TextMark::error(3, 3), TextMark::error(3, 5)]);
        assert_eq!(marks.len(), 1);
        marks.push(TextMark::note(7, 7));
        assert_eq!(marks.len(), 1);
    }

    #[test]
    fn setting_marks_replaces_rather_than_appends() {
        let mut marks = TextMarkSet::default();
        marks.set([TextMark::error(0, 4)]);
        marks.set([TextMark::note(6, 9)]);
        assert_eq!(marks.len(), 1);
        assert_eq!(marks.as_slice()[0].kind, TextMarkKind::Note);
    }
