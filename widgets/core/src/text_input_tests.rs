    use super::*;
    use std::cell::RefCell;

    /// A field on a bare `Cx`, plus every `Changed` it emits.
    fn field(text: &str) -> (Cx, TextInputRef, Rc<RefCell<Vec<String>>>) {
        let changes = Rc::new(RefCell::new(Vec::new()));
        let seen = changes.clone();
        let mut cx = Cx::new(Box::new(move |_, event| {
            if let Event::Actions(actions) = event {
                for action in actions.iter() {
                    if let TextInputAction::Changed(text) = action.as_widget_action().cast() {
                        seen.borrow_mut().push(text);
                    }
                }
            }
        }));
        let input = cx.with_vm(|vm| {
            crate::script_mod(vm);
            let value = vm.eval(crate::makepad_script::script! {
                use mod.prelude.widgets.*
                TextInput {}
            });
            WidgetRef::script_from_value(vm, value).as_text_input()
        });
        input.set_text(&mut cx, text);
        (cx, input, changes)
    }

    #[test]
    fn text_input_semantics_sets_submit_on_enter_only_for_multiline_submit() {
        let (cx, field, _) = field("");
        let mut input = field.borrow_mut().unwrap();
        let mut node = a11y_tree::Node::default();
        for (multiline, submit) in [(true, true), (true, false), (false, true)] {
            input.is_multiline = multiline;
            input.submit_on_enter = submit;
            input.semantics(&cx, &mut node);
            assert_eq!(node.states.contains(a11y_tree::States::MULTILINE), multiline);
            assert_eq!(node.states.contains(a11y_tree::States::SUBMIT_ON_ENTER), multiline && submit);
        }
    }

    fn caret(cx: &mut Cx, input: &TextInputRef, index: usize) {
        input.set_cursor(cx, Cursor { index, prefer_next_row: false }, false);
    }

    fn selection(input: &TextInputRef) -> (usize, usize) {
        let selection = input.selection();
        (selection.start().index, selection.end().index)
    }

    /// Typing goes through the private edit path, exactly as a key event would.
    fn type_text(cx: &mut Cx, input: &TextInputRef, text: &str) {
        let mut inner = input.borrow_mut().unwrap();
        inner.create_or_extend_edit_group(EditKind::Insert);
        let start = inner.selection.start().index;
        let end = inner.selection.end().index;
        inner.apply_edit(cx, Edit { start, end, replace_with: text.into() });
    }

    fn cx_edit(start: usize, end: usize, replace_with: &str) -> Edit {
        Edit { start, end, replace_with: replace_with.into() }
    }

    fn undo(cx: &mut Cx, input: &TextInputRef) -> bool {
        input.borrow_mut().unwrap().undo(cx)
    }

    fn redo(cx: &mut Cx, input: &TextInputRef) -> bool {
        input.borrow_mut().unwrap().redo(cx)
    }

    /// Writing the text it already has still drops the undo history and keeps
    /// the caret in the text, and leaves the layout to the draw that made it.
    #[test]
    fn repeat_set_text_keeps_its_effects() {
        let (mut cx, input, _) = field("abc");
        caret(&mut cx, &input, 3);
        type_text(&mut cx, &input, "d");
        input.set_text(&mut cx, "abcd");
        assert!(!undo(&mut cx, &input));
        assert_eq!(selection(&input), (4, 4));
        input.set_text(&mut cx, "ab");
        assert_eq!(selection(&input), (2, 2));
        let mut inner = input.borrow_mut().unwrap();
        let same = inner.selection;
        assert!(!inner.place_selection(same));
        assert!(inner.place_selection(Selection { anchor: Cursor { index: 0, prefer_next_row: false }, cursor: Cursor { index: 0, prefer_next_row: false } }));
    }

    #[test]
    fn replace_range_edits_the_text_and_carries_the_selection_across() {
        let (mut cx, input, changes) = field("hello world");

        // An insertion at the caret leaves the caret after the new text.
        caret(&mut cx, &input, 5);
        input.replace_range(&mut cx, 5..5, " big", UndoGroup::New).unwrap();
        assert_eq!(input.text(), "hello big world");
        assert_eq!(selection(&input), (9, 9));
        cx.handle_actions();
        assert_eq!(*changes.borrow(), vec!["hello big world".to_string()]);

        // A selection over the replaced range collapses after the replacement.
        input.set_selection(&mut cx, Selection {
            anchor: Cursor { index: 6, prefer_next_row: false },
            cursor: Cursor { index: 9, prefer_next_row: false },
        });
        input.replace_range(&mut cx, 6..9, "small", UndoGroup::New).unwrap();
        assert_eq!(input.text(), "hello small world");
        assert_eq!(selection(&input), (11, 11));

        // A caret before the range stays put; one after it shifts with the text.
        caret(&mut cx, &input, 2);
        input.replace_range(&mut cx, 6..11, "tiny", UndoGroup::New).unwrap();
        assert_eq!(input.text(), "hello tiny world");
        assert_eq!(selection(&input), (2, 2));
        caret(&mut cx, &input, 16);
        input.replace_range(&mut cx, 6..10, "enormous", UndoGroup::New).unwrap();
        assert_eq!(input.text(), "hello enormous world");
        assert_eq!(selection(&input), (20, 20));

        // Deleting is just an empty replacement.
        input.replace_range(&mut cx, 5..14, "", UndoGroup::New).unwrap();
        assert_eq!(input.text(), "hello world");
        assert_eq!(selection(&input), (11, 11));
    }

    #[test]
    fn replace_range_refuses_bad_ranges_and_read_only_fields_untouched() {
        let (mut cx, input, changes) = field("héllo");
        caret(&mut cx, &input, 3);
        // Splitting the two-byte é, running past the end, and a backwards range.
        for range in [1..2, 0..99, 3..2] {
            assert_eq!(
                input.replace_range(&mut cx, range, "x", UndoGroup::New),
                Err(ReplaceRangeError::InvalidRange)
            );
        }
        input.set_is_read_only(&mut cx, true);
        assert_eq!(
            input.replace_range(&mut cx, 0..0, "x", UndoGroup::New),
            Err(ReplaceRangeError::ReadOnly)
        );
        assert_eq!(input.text(), "héllo");
        assert_eq!(selection(&input), (3, 3));
        cx.handle_actions();
        assert!(changes.borrow().is_empty());
        // Nothing to undo either.
        input.set_is_read_only(&mut cx, false);
        assert!(!undo(&mut cx, &input));
    }

    #[test]
    fn replace_range_goes_through_the_input_filter() {
        let (mut cx, input, _) = field("12");
        input.set_is_numeric_only(&mut cx, true);
        input.replace_range(&mut cx, 2..2, "3a4", UndoGroup::New).unwrap();
        assert_eq!(input.text(), "1234");
        // Text that filters to nothing is refused, and must not delete the range
        // it was meant to replace.
        for range in [4..4, 0..4] {
            assert_eq!(
                input.replace_range(&mut cx, range, "abc", UndoGroup::New),
                Err(ReplaceRangeError::Rejected)
            );
        }
        assert_eq!(input.text(), "1234");
        // An explicitly empty text is a deletion, though.
        input.replace_range(&mut cx, 0..2, "", UndoGroup::New).unwrap();
        assert_eq!(input.text(), "34");
        assert!(undo(&mut cx, &input));
        assert!(undo(&mut cx, &input));
        assert_eq!(input.text(), "12");
        assert!(!undo(&mut cx, &input));
    }

    #[test]
    fn replacing_text_with_itself_is_not_an_edit() {
        let (mut cx, input, changes) = field("hello");
        input.replace_range(&mut cx, 0..5, "hello", UndoGroup::New).unwrap();
        input.replace_range(&mut cx, 5..5, "", UndoGroup::New).unwrap();
        cx.handle_actions();
        assert!(changes.borrow().is_empty());
        assert!(!undo(&mut cx, &input));
    }

    #[test]
    fn a_caret_carried_through_a_replacement_never_ends_up_before_it() {
        // Replacing the base letter of "b́" (b plus a combining acute) with "c"
        // joins the new letter to the accent; the caret goes after both.
        let (mut cx, input, _) = field("ab\u{301}");
        caret(&mut cx, &input, 1);
        input.replace_range(&mut cx, 1..2, "c", UndoGroup::New).unwrap();
        assert_eq!(input.text(), "ac\u{301}");
        assert_eq!(selection(&input), (4, 4));
    }

    #[test]
    fn a_composition_left_behind_by_undo_or_a_delete_does_not_break_edits() {
        // Undoing the keyboard's preview ends the composition outright.
        let (mut cx, input, _) = field("abc");
        caret(&mut cx, &input, 3);
        {
            let mut inner = input.borrow_mut().unwrap();
            inner.create_or_extend_edit_group(EditKind::Other);
            inner.apply_edit(&mut cx, cx_edit(3, 3, "に"));
            inner.composition_start = 3;
            inner.composition_end = 6;
        }
        assert!(input.is_composing());
        assert!(undo(&mut cx, &input));
        assert_eq!(input.text(), "abc");
        assert!(!input.is_composing());

        // A composition that a delete has truncated is trimmed to what is left of
        // it, and one that is entirely gone is dropped, instead of indexing past
        // the text.
        let (mut cx, input, _) = field("abc 你");
        caret(&mut cx, &input, 7);
        {
            let mut inner = input.borrow_mut().unwrap();
            inner.composition_start = 4;
            inner.composition_end = 10;
        }
        input.replace_range(&mut cx, 0..0, "X", UndoGroup::New).unwrap();
        assert_eq!(input.text(), "Xabc 你");
        let inner = input.borrow().unwrap();
        assert_eq!((inner.composition_start, inner.composition_end), (5, 8));
        drop(inner);
        let (mut cx, input, _) = field("abc");
        {
            let mut inner = input.borrow_mut().unwrap();
            inner.composition_start = 3;
            inner.composition_end = 6;
        }
        input.replace_range(&mut cx, 0..0, "X", UndoGroup::New).unwrap();
        assert_eq!(input.text(), "Xabc");
        assert!(!input.is_composing());
    }

    #[test]
    fn extend_shares_an_undo_step_only_with_the_previous_external_edit() {
        // A run of extended edits is one step.
        let (mut cx, input, _) = field("");
        input.replace_range(&mut cx, 0..0, "hello", UndoGroup::New).unwrap();
        input.replace_range(&mut cx, 5..5, " world", UndoGroup::Extend).unwrap();
        input.replace_range(&mut cx, 6..11, "there", UndoGroup::Extend).unwrap();
        assert_eq!(input.text(), "hello there");
        assert!(undo(&mut cx, &input));
        assert_eq!(input.text(), "");
        assert!(redo(&mut cx, &input));
        assert_eq!(input.text(), "hello there");

        // Typing in between splits the steps in three.
        let (mut cx, input, _) = field("");
        input.replace_range(&mut cx, 0..0, "hello", UndoGroup::New).unwrap();
        type_text(&mut cx, &input, "!");
        assert_eq!(input.text(), "hello!");
        input.replace_range(&mut cx, 6..6, " world", UndoGroup::Extend).unwrap();
        assert_eq!(input.text(), "hello! world");
        assert!(undo(&mut cx, &input));
        assert_eq!(input.text(), "hello!");
        assert!(undo(&mut cx, &input));
        assert_eq!(input.text(), "hello");
        assert!(undo(&mut cx, &input));
        assert_eq!(input.text(), "");

        // And so does asking for a new step.
        let (mut cx, input, _) = field("");
        input.replace_range(&mut cx, 0..0, "a", UndoGroup::New).unwrap();
        input.replace_range(&mut cx, 1..1, "b", UndoGroup::Extend).unwrap();
        input.replace_range(&mut cx, 2..2, "c", UndoGroup::New).unwrap();
        assert!(undo(&mut cx, &input));
        assert_eq!(input.text(), "ab");
        assert!(undo(&mut cx, &input));
        assert_eq!(input.text(), "");
    }

    #[test]
    fn an_edit_beside_a_composition_moves_it_and_one_inside_is_refused() {
        let (mut cx, input, _) = field("abc 你好");
        let composition = |input: &TextInputRef| {
            let inner = input.borrow().unwrap();
            (inner.composition_start, inner.composition_end)
        };
        // Moving the caret ends a composition, as it would for the IME, so place
        // it before pretending the IME is composing 你好.
        caret(&mut cx, &input, 10);
        {
            let mut inner = input.borrow_mut().unwrap();
            inner.composition_start = 4;
            inner.composition_end = 10;
        }
        assert!(input.is_composing());

        // Before the composition: it shifts along with the caret.
        input.replace_range(&mut cx, 0..0, "X", UndoGroup::New).unwrap();
        assert_eq!(input.text(), "Xabc 你好");
        assert_eq!(composition(&input), (5, 11));
        assert_eq!(selection(&input), (11, 11));
        assert!(input.is_composing());

        // After it: nothing moves.
        input.replace_range(&mut cx, 11..11, "!", UndoGroup::Extend).unwrap();
        assert_eq!(input.text(), "Xabc 你好!");
        assert_eq!(composition(&input), (5, 11));

        // Touching its edges is fine; overlapping it is not.
        input.replace_range(&mut cx, 1..5, "", UndoGroup::Extend).unwrap();
        assert_eq!(input.text(), "X你好!");
        assert_eq!(composition(&input), (1, 7));
        for range in [4..4, 4..7, 0..4, 1..8] {
            assert_eq!(
                input.replace_range(&mut cx, range, "no", UndoGroup::Extend),
                Err(ReplaceRangeError::Composing)
            );
        }
        assert_eq!(input.text(), "X你好!");
        assert_eq!(composition(&input), (1, 7));
    }
