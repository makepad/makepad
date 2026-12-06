    use super::{extend_from_unit, selection_range, word_bounds};

    #[test]
    fn words_whitespace_and_punctuation() {
        let t = "read apps/code/src/main.rs:1-80";
        assert_eq!(word_bounds(t, 1), (0, 4));
        // A caret right after a word is on that word.
        assert_eq!(word_bounds(t, 4), (0, 4));
        assert_eq!(word_bounds(t, 6), (5, 9));
        assert_eq!(word_bounds(t, 9), (5, 9));
        assert_eq!(word_bounds(t, 10), (10, 14));
        assert_eq!(word_bounds("a  b", 2), (1, 3));
        assert_eq!(word_bounds("x->y", 2), (2, 3));
        assert_eq!(word_bounds(t, t.len()), (29, 31));
        assert_eq!(word_bounds("", 0), (0, 0));
        assert_eq!(word_bounds("héllo wörld", 8), (7, 13));
    }

    #[test]
    fn ranges_read_in_order_and_units_stay_whole() {
        assert_eq!(selection_range(Some((5, 3)), Some((2, 9))), Some(((2, 9), (5, 3))));
        assert_eq!(selection_range(Some((4, 9)), Some((4, 2))), Some(((4, 2), (4, 9))));
        assert_eq!(selection_range(None, Some((1, 1))), None);
        let word = Some(((3, 5), (3, 9)));
        assert_eq!(extend_from_unit(word, Some((3, 5)), (6, 2)), (Some((3, 5)), (6, 2)));
        assert_eq!(extend_from_unit(word, Some((3, 5)), (1, 0)), (Some((3, 9)), (1, 0)));
        assert_eq!(extend_from_unit(word, Some((3, 5)), (3, 7)), (Some((3, 5)), (3, 9)));
        assert_eq!(extend_from_unit(None, Some((2, 2)), (4, 4)), (Some((2, 2)), (4, 4)));
    }
